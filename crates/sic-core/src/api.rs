use std::sync::Arc;

use axum::{Json, Router, extract::State, routing::get};

use crate::{
    host_monitor::{HostResourceProvider, HostResourceSnapshot, SystemHostResourceProvider},
    manifest::ComponentManifest,
    registry::Registry,
};

#[derive(Clone)]
pub struct ApiState {
    registry: Arc<Registry>,
    host_resources: Arc<dyn HostResourceProvider>,
}

impl ApiState {
    pub fn new(registry: Registry) -> Self {
        Self::with_host_resources(registry, SystemHostResourceProvider)
    }

    pub fn with_host_resources(
        registry: Registry,
        host_resources: impl HostResourceProvider + 'static,
    ) -> Self {
        Self {
            registry: Arc::new(registry),
            host_resources: Arc::new(host_resources),
        }
    }

    fn components(&self) -> Vec<ComponentManifest> {
        self.registry.list()
    }

    fn host_resources(&self) -> HostResourceSnapshot {
        self.host_resources.snapshot()
    }
}

pub fn router(registry: Registry) -> Router {
    let state = ApiState::new(registry);
    Router::new()
        .route("/health", get(health))
        .route("/v1/components", get(list_components))
        .route("/v1/host/resources", get(host_resources))
        .with_state(state)
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "software-ia-container",
        "api_version": "v1"
    }))
}

async fn list_components(State(state): State<ApiState>) -> Json<Vec<ComponentManifest>> {
    Json(state.components())
}

async fn host_resources(
    State(state): State<ApiState>,
) -> Json<HostResourceSnapshot> {
    Json(state.host_resources())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_monitor::{DiskResourceSnapshot, GpuResourceSnapshot};

    struct MockHostResourceProvider;

    impl HostResourceProvider for MockHostResourceProvider {
        fn snapshot(&self) -> HostResourceSnapshot {
            HostResourceSnapshot {
                cpu_logical_threads: 8,
                cpu_physical_cores: Some(4),
                memory_total_bytes: 16_000,
                memory_used_bytes: 6_000,
                memory_available_bytes: 10_000,
                disks: vec![DiskResourceSnapshot {
                    name: "test-disk".into(),
                    mount_point: "/".into(),
                    filesystem: "test-fs".into(),
                    total_bytes: 100,
                    available_bytes: 40,
                    used_bytes: 60,
                }],
                gpu: GpuResourceSnapshot {
                    detected: false,
                    telemetry_available: false,
                    note: "GPU telemetry unavailable in test provider.",
                },
            }
        }
    }

    #[tokio::test]
    async fn health_endpoint_returns_service_status() {
        let response = health().await.0;
        assert_eq!(response["status"], "ok");
        assert_eq!(response["api_version"], "v1");
    }

    #[tokio::test]
    async fn component_state_returns_an_empty_list_by_default() {
        let state = ApiState::new(Registry::default());
        assert!(state.components().is_empty());
    }

    #[tokio::test]
    async fn host_resource_state_uses_the_injected_provider() {
        let state = ApiState::with_host_resources(Registry::default(), MockHostResourceProvider);
        let snapshot = state.host_resources();
        assert_eq!(snapshot.cpu_logical_threads, 8);
        assert_eq!(snapshot.memory_available_bytes, 10_000);
        assert_eq!(snapshot.disks[0].used_bytes, 60);
        assert!(!snapshot.gpu.telemetry_available);
    }
}
