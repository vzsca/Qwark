use std::{sync::Arc, time::Duration};

use crate::runtime::{
    DockerRuntime, PodmanRuntime, RuntimeAdapter, RuntimeHealth, RuntimeInfo,
};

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
                    detail: Some(error.to_string()),
                },
                Err(_) => RuntimeInfo {
                    kind,
                    health: RuntimeHealth::Degraded,
                    detail: Some("runtime health probe exceeded 3 seconds".into()),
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
    use async_trait::async_trait;
    use crate::runtime::{RuntimeError, RuntimeKind};

    struct MockRuntime {
        kind: RuntimeKind,
        health: RuntimeHealth,
    }

    #[async_trait]
    impl RuntimeAdapter for MockRuntime {
        fn kind(&self) -> RuntimeKind {
            self.kind.clone()
        }

        async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
            Ok(RuntimeInfo {
                kind: self.kind.clone(),
                health: self.health.clone(),
                detail: Some("mock runtime".into()),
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
}
