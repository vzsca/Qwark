use std::{sync::Arc, time::Duration};

use crate::runtime::{
    DockerRuntime, PodmanRuntime, RuntimeAdapter, RuntimeHealth, RuntimeInfo, RuntimeKind,
    RuntimeRequirements, runtime_diagnostic,
};
use crate::runtime_config::RuntimeConfig;

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Discovers configured execution runtimes without starting or mutating workloads.
/// Runtime lifecycle operations remain behind their dedicated authorization controller.
pub(crate) struct RuntimeManager {
    adapters: Vec<Arc<dyn RuntimeAdapter>>,
}

impl RuntimeManager {
    pub(crate) fn new(adapters: Vec<Arc<dyn RuntimeAdapter>>) -> Self {
        Self { adapters }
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
                && status.capabilities.container_lifecycle
                && status.capabilities.satisfies(requirements))
            .then(|| adapter.kind())
        })
    }

    pub(crate) async fn health(&self) -> Vec<RuntimeInfo> {
        let mut results = Vec::with_capacity(self.adapters.len());
        for adapter in &self.adapters {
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
            results.push(info);
        }
        results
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
    use crate::runtime::{RuntimeCapabilities, RuntimeError, RuntimeKind};
    use async_trait::async_trait;

    struct MockRuntime {
        kind: RuntimeKind,
        health: RuntimeHealth,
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
            Ok(RuntimeInfo {
                kind: self.kind.clone(),
                health: self.health.clone(),
                capabilities: self.capabilities(),
                detail: Some("mock runtime".into()),
                diagnostic: None,
            })
        }
    }

    #[tokio::test]
    async fn reports_each_registered_runtime() {
        let manager = RuntimeManager::new(vec![
            Arc::new(MockRuntime {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Available,
            }),
            Arc::new(MockRuntime {
                kind: RuntimeKind::Podman,
                health: RuntimeHealth::Unavailable,
            }),
        ]);
        let statuses = manager.health().await;
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].kind, RuntimeKind::Docker);
        assert_eq!(statuses[0].health, RuntimeHealth::Available);
        assert_eq!(statuses[1].kind, RuntimeKind::Podman);
        assert_eq!(statuses[1].health, RuntimeHealth::Unavailable);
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
        assert_eq!(manager.select(&statuses, requirements), None);

        let mut available = statuses;
        available[0].health = RuntimeHealth::Available;
        assert_eq!(
            manager.select(&available, requirements),
            Some(RuntimeKind::Docker)
        );
    }

    #[test]
    fn selection_is_deterministic_and_skips_unhealthy_adapters() {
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
            None
        );
    }
}
