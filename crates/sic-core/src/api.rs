use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::sync::Semaphore;

use crate::{
    host_monitor::{HostResourceProvider, HostResourceSnapshot, SystemHostResourceProvider},
    manifest::ComponentManifest,
    registry::Registry,
    runtime::RuntimeInfo,
    runtime_config::RuntimeConfig,
    runtime_manager::RuntimeManager,
};

#[derive(Clone)]
pub struct ApiState {
    registry: Arc<Registry>,
    host_resources: Arc<dyn HostResourceProvider>,
    runtime: Arc<RuntimeManager>,
}

impl ApiState {
    pub fn new(registry: Registry) -> Self {
        Self::with_providers(
            registry,
            SystemHostResourceProvider,
            RuntimeManager::default(),
        )
    }

    pub fn with_runtime_config(registry: Registry, config: RuntimeConfig) -> Self {
        Self::with_providers(
            registry,
            SystemHostResourceProvider,
            RuntimeManager::from_config(config),
        )
    }

    pub fn with_host_resources(
        registry: Registry,
        host_resources: impl HostResourceProvider + 'static,
    ) -> Self {
        Self::with_providers(registry, host_resources, RuntimeManager::default())
    }

    fn with_providers(
        registry: Registry,
        host_resources: impl HostResourceProvider + 'static,
        runtime: RuntimeManager,
    ) -> Self {
        Self {
            registry: Arc::new(registry),
            host_resources: Arc::new(host_resources),
            runtime: Arc::new(runtime),
        }
    }

    fn components(&self) -> Vec<ComponentManifest> {
        self.registry.list()
    }

    fn host_resources(&self) -> HostResourceSnapshot {
        self.host_resources.snapshot()
    }

    async fn runtimes(&self) -> Vec<RuntimeInfo> {
        self.runtime.start_monitor();
        self.runtime.snapshot().await
    }
}

static API_CONCURRENCY: Semaphore = Semaphore::const_new(32);

pub fn router(registry: Registry) -> Router {
    router_with_state(ApiState::new(registry))
}

pub fn router_with_runtime_config(registry: Registry, config: RuntimeConfig) -> Router {
    router_with_state(ApiState::with_runtime_config(registry, config))
}

fn router_with_state(state: ApiState) -> Router {
    state.runtime.start_monitor();
    Router::new()
        .route("/health", get(health))
        .route("/v1/components", get(list_components))
        .route("/v1/host/resources", get(host_resources))
        .route("/v1/runtimes", get(runtime_status))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn(protect_local_api))
        .with_state(state)
}

async fn protect_local_api(request: Request<Body>, next: Next) -> Response {
    let host_is_local = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| {
            matches!(
                host.to_ascii_lowercase().as_str(),
                "localhost"
                    | "localhost:4317"
                    | "127.0.0.1"
                    | "127.0.0.1:4317"
                    | "[::1]"
                    | "[::1]:4317"
            )
        });
    let origin_is_local = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|origin| {
            matches!(
                origin.to_ascii_lowercase().as_str(),
                "http://localhost:4317" | "http://127.0.0.1:4317" | "http://[::1]:4317"
            )
        });

    if !host_is_local || !origin_is_local {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(_permit) = API_CONCURRENCY.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::time::timeout(Duration::from_secs(10), next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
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
) -> Result<Json<HostResourceSnapshot>, StatusCode> {
    tokio::task::spawn_blocking(move || Json(state.host_resources()))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn runtime_status(State(state): State<ApiState>) -> Json<Vec<RuntimeInfo>> {
    Json(state.runtimes().await)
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
                    detected: None,
                    telemetry_available: false,
                    note: "GPU telemetry unavailable in test provider.",
                },
            }
        }
    }

    #[test]
    fn router_construction_is_safe_without_a_tokio_runtime() {
        let _router = router(Registry::default());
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
    async fn runtime_status_reports_the_configured_docker_adapter() {
        let state = ApiState::new(Registry::default());
        state.runtime.refresh().await;
        let runtimes = state.runtimes().await;
        assert_eq!(runtimes.len(), 2);
        assert_eq!(runtimes[0].kind, crate::runtime::RuntimeKind::Docker);
        assert_eq!(runtimes[1].kind, crate::runtime::RuntimeKind::Podman);
        assert!(runtimes[0].capabilities.container_lifecycle);
        assert!(runtimes[0].capabilities.resource_limits);
        assert!(runtimes[0].capabilities.isolated_network);
        assert!(runtimes[0].capabilities.read_only_rootfs);
        assert_eq!(
            runtimes[1].capabilities,
            crate::runtime::RuntimeCapabilities::default()
        );
        assert!(runtimes.iter().all(|runtime| {
            matches!(
                runtime.health,
                crate::runtime::RuntimeHealth::Available
                    | crate::runtime::RuntimeHealth::Unavailable
                    | crate::runtime::RuntimeHealth::Degraded
            )
        }));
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
