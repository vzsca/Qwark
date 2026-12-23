use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::RwLock;

use crate::runtime::{
    DockerRuntime, PodmanRuntime, RuntimeAdapter, RuntimeHealth, RuntimeInfo, RuntimeKind,
    RuntimeRequirements, runtime_diagnostic,
};
use crate::runtime_config::RuntimeConfig;

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MONITOR_INTERVAL: Duration = Duration::from_secs(15);

/// Discovers configured execution runtimes without starting or mutating workloads.
/// Runtime lifecycle operations remain behind their dedicated authorization controller.
pub(crate) struct RuntimeManager {
    adapters: Vec<Arc<dyn RuntimeAdapter>>,
    statuses: Arc<RwLock<Vec<RuntimeInfo>>>,
    monitor_started: AtomicBool,
}

impl RuntimeManager {
    pub(crate) fn new(adapters: Vec<Arc<dyn RuntimeAdapter>>) -> Self {
        Self {
            adapters,
            statuses: Arc::new(RwLock::new(Vec::new())),
            monitor_started: AtomicBool::new(false),
        }
    }

    pub(crate) fn from_config(config: RuntimeConfig) -> Self {
        let docker = config
            .docker_executable
            .map(|path| DockerRuntime::new(path.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let podman = config
            .podman_executable
            .map(|path| PodmanRuntime::new(path.to_string_lossy().into_owned()))
            .unwrap_or_default();
        Self::new(vec![Arc::new(docker), Arc::new(podman)])
    }

    /// Selects the first healthy registered runtime satisfying the workload requirements.
    /// Registration order is the deterministic tie-breaker; health never grants permission.
    #[allow(dead_code)] // Used by the component scheduler once runtime dispatch is wired.
    pub(crate) fn select(
        &self,
        statuses: &[RuntimeInfo],
        requirements: RuntimeRequirements,
    ) -> Option<RuntimeKind> {
        self.adapters.iter().find_map(|adapter| {
            let status = statuses
                .iter()
                .find(|status| status.kind == adapter.kind())?;
            (status.health == RuntimeHealth::Available
                && status.capabilities.satisfies(requirements))
            .then(|| adapter.kind())
        })
    }

    /// Probes every adapter independently and atomically publishes a fresh snapshot.
    pub(crate) async fn refresh(&self) -> Vec<RuntimeInfo> {
        let mut probes = tokio::task::JoinSet::new();
        for (index, adapter) in self.adapters.iter().cloned().enumerate() {
            probes.spawn(async move {
                let kind = adapter.kind();
                let result = tokio::time::timeout(PROBE_TIMEOUT, adapter.health()).await;
                let info = match result {
                    Ok(Ok(info)) => info,
                    Ok(Err(error)) => RuntimeInfo {
                        kind,
                        health: RuntimeHealth::Degraded,
                        capabilities: adapter.capabilities(),
                        detail: Some(error.to_string()),
                        diagnostic: Some(runtime_diagnostic(&error).into()),
                    },
                    Err(_) => RuntimeInfo {
                        kind,
                        health: RuntimeHealth::Degraded,
                        capabilities: adapter.capabilities(),
                        detail: Some("runtime health probe exceeded 3 seconds".into()),
                        diagnostic: Some("probe_timeout".into()),
                    },
                };
                (index, info)
            });
        }

        // JoinSet yields tasks in completion order; restore registration order
        // so runtime selection remains deterministic.
        let mut ordered_results = vec![None; self.adapters.len()];
        while let Some(joined) = probes.join_next().await {
            if let Ok((index, info)) = joined {
                ordered_results[index] = Some(info);
            }
        }
        let results: Vec<RuntimeInfo> = ordered_results
            .into_iter()
            .enumerate()
            .map(|(index, info)| {
                info.unwrap_or_else(|| RuntimeInfo {
                    kind: self.adapters[index].kind(),
                    health: RuntimeHealth::Degraded,
                    capabilities: self.adapters[index].capabilities(),
                    detail: Some("runtime health probe task failed".into()),
                    diagnostic: Some("probe_task_failed".into()),
                })
            })
            .collect();
        {
            let mut previous = self.statuses.write().await;
            for current in &results {
                if let Some(old) = previous.iter().find(|old| old.kind == current.kind) {
                    if old.health != current.health {
                        match &current.health {
                            RuntimeHealth::Available => tracing::info!(
                                runtime = ?current.kind,
                                previous = ?old.health,
                                "Runtime health recovered"
                            ),
                            RuntimeHealth::Unavailable | RuntimeHealth::Degraded => tracing::warn!(
                                runtime = ?current.kind,
                                previous = ?old.health,
                                health = ?current.health,
                                diagnostic = current.diagnostic.as_deref().unwrap_or("none"),
                                "Runtime health changed"
                            ),
                        }
                    } else if old.detail != current.detail {
                        tracing::info!(
                            runtime = ?current.kind,
                            detail = current.detail.as_deref().unwrap_or("none"),
                            "Runtime runtime information changed"
                        );
                    }
                }
            }
            *previous = results.clone();
        }
        results
    }

    /// Returns the last completed probe snapshot without invoking runtime processes.
    pub(crate) async fn snapshot(&self) -> Vec<RuntimeInfo> {
        self.statuses.read().await.clone()
    }

    /// Starts one background monitor. Repeated calls are intentionally idempotent.
    pub(crate) fn start_monitor(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // Router construction is synchronous and may happen before a Tokio
            // runtime exists. Leave the flag clear so the first request can retry.
            return;
        };
        if self.monitor_started.swap(true, Ordering::AcqRel) {
            return;
        }

        let manager = Arc::downgrade(self);
        handle.spawn(async move {
            loop {
                let Some(manager) = manager.upgrade() else {
                    break;
                };
                manager.refresh().await;
                drop(manager);
                tokio::time::sleep(MONITOR_INTERVAL).await;
            }
        });
    }
}

impl Default for RuntimeManager {
    fn default() -> Self {
        Self::new(vec![
            Arc::new(DockerRuntime::default()),
            Arc::new(PodmanRuntime::default()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{RuntimeCapabilities, RuntimeError};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockRuntime {
        kind: RuntimeKind,
        health: RuntimeHealth,
        calls: Arc<AtomicUsize>,
        delay: Duration,
    }

    #[async_trait]
    impl RuntimeAdapter for MockRuntime {
        fn kind(&self) -> RuntimeKind {
            self.kind.clone()
        }

        fn capabilities(&self) -> RuntimeCapabilities {
            if self.kind == RuntimeKind::Docker {
                RuntimeCapabilities {
                    container_lifecycle: true,
                    resource_limits: true,
                    isolated_network: true,
                    read_only_rootfs: true,
                }
            } else {
                RuntimeCapabilities::default()
            }
        }

        async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
            tokio::time::sleep(self.delay).await;
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(RuntimeInfo {
                kind: self.kind.clone(),
                health: self.health.clone(),
                capabilities: self.capabilities(),
                detail: Some("mock runtime".into()),
                diagnostic: None,
            })
        }
    }

    fn mock(kind: RuntimeKind, health: RuntimeHealth) -> (Arc<MockRuntime>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(MockRuntime {
                kind,
                health,
                calls: Arc::clone(&calls),
                delay: Duration::ZERO,
            }),
            calls,
        )
    }

    #[tokio::test]
    async fn reports_each_registered_runtime_and_caches_snapshot() {
        let (docker, docker_calls) = mock(RuntimeKind::Docker, RuntimeHealth::Available);
        let (podman, podman_calls) = mock(RuntimeKind::Podman, RuntimeHealth::Unavailable);
        let manager = RuntimeManager::new(vec![docker, podman]);
        let statuses = manager.refresh().await;
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].kind, RuntimeKind::Docker);
        assert_eq!(statuses[0].health, RuntimeHealth::Available);
        assert_eq!(statuses[1].kind, RuntimeKind::Podman);
        assert_eq!(statuses[1].health, RuntimeHealth::Unavailable);
        assert_eq!(manager.snapshot().await, statuses);
        assert_eq!(docker_calls.load(Ordering::Relaxed), 1);
        assert_eq!(podman_calls.load(Ordering::Relaxed), 1);
        manager.snapshot().await;
        assert_eq!(docker_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn runtime_probes_run_concurrently_without_changing_registration_order() {
        let docker_calls = Arc::new(AtomicUsize::new(0));
        let podman_calls = Arc::new(AtomicUsize::new(0));
        let docker: Arc<dyn RuntimeAdapter> = Arc::new(MockRuntime {
            kind: RuntimeKind::Docker,
            health: RuntimeHealth::Available,
            calls: Arc::clone(&docker_calls),
            delay: Duration::from_millis(400),
        });
        let podman: Arc<dyn RuntimeAdapter> = Arc::new(MockRuntime {
            kind: RuntimeKind::Podman,
            health: RuntimeHealth::Available,
            calls: Arc::clone(&podman_calls),
            delay: Duration::from_millis(400),
        });
        let manager = RuntimeManager::new(vec![docker, podman]);

        let statuses = tokio::time::timeout(Duration::from_millis(700), manager.refresh())
            .await
            .expect("independent runtime probes should finish concurrently");

        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].kind, RuntimeKind::Docker);
        assert_eq!(statuses[1].kind, RuntimeKind::Podman);
        assert!(
            statuses
                .iter()
                .all(|status| status.health == RuntimeHealth::Available)
        );
        assert_eq!(docker_calls.load(Ordering::Relaxed), 1);
        assert_eq!(podman_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn monitor_start_without_runtime_can_be_retried() {
        let manager = Arc::new(RuntimeManager::default());
        manager.start_monitor();
        assert!(!manager.monitor_started.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn monitor_starts_once_and_publishes_initial_snapshot() {
        let (docker, calls) = mock(RuntimeKind::Docker, RuntimeHealth::Available);
        let manager = Arc::new(RuntimeManager::new(vec![docker]));
        manager.start_monitor();
        manager.start_monitor();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !manager.snapshot().await.is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("monitor should publish its initial probe");

        assert_eq!(manager.snapshot().await[0].health, RuntimeHealth::Available);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn default_manager_registers_docker_and_podman() {
        let manager = RuntimeManager::default();
        assert_eq!(manager.adapters.len(), 2);
        assert_eq!(manager.adapters[0].kind(), RuntimeKind::Docker);
        assert_eq!(manager.adapters[1].kind(), RuntimeKind::Podman);
    }

    #[test]
    fn selects_only_healthy_runtimes_with_required_capabilities() {
        let manager = RuntimeManager::default();
        let statuses = vec![
            RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Unavailable,
                capabilities: manager.adapters[0].capabilities(),
                detail: None,
                diagnostic: None,
            },
            RuntimeInfo {
                kind: RuntimeKind::Podman,
                health: RuntimeHealth::Available,
                capabilities: manager.adapters[1].capabilities(),
                detail: None,
                diagnostic: None,
            },
        ];
        let requirements = RuntimeRequirements {
            container_lifecycle: true,
            ..RuntimeRequirements::default()
        };
        // Podman now supports generic container lifecycle, so it is the
        // fallback while Docker is unavailable.
        assert_eq!(
            manager.select(&statuses, requirements),
            Some(RuntimeKind::Podman)
        );
        let mut nothing_available = statuses.clone();
        nothing_available[1].health = RuntimeHealth::Unavailable;
        assert_eq!(manager.select(&nothing_available, requirements), None);

        let mut available = statuses;
        available[0].health = RuntimeHealth::Available;
        assert_eq!(
            manager.select(&available, requirements),
            Some(RuntimeKind::Docker)
        );
    }

    #[test]
    fn selection_is_deterministic_and_falls_back_to_compatible_runtime() {
        let manager = RuntimeManager::default();
        let statuses = vec![
            RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Available,
                capabilities: manager.adapters[0].capabilities(),
                detail: None,
                diagnostic: None,
            },
            RuntimeInfo {
                kind: RuntimeKind::Podman,
                health: RuntimeHealth::Available,
                capabilities: manager.adapters[1].capabilities(),
                detail: None,
                diagnostic: None,
            },
        ];
        assert_eq!(
            manager.select(&statuses, RuntimeRequirements::default()),
            Some(RuntimeKind::Docker)
        );

        let mut docker_unavailable = statuses;
        docker_unavailable[0].health = RuntimeHealth::Unavailable;
        assert_eq!(
            manager.select(&docker_unavailable, RuntimeRequirements::default()),
            Some(RuntimeKind::Podman)
        );
    }
}
