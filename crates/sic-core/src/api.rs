use std::sync::Arc;

use axum::{Json, Router, extract::State, routing::get};

use crate::{manifest::ComponentManifest, registry::Registry};

#[derive(Clone)]
pub struct ApiState {
    registry: Arc<Registry>,
}

impl ApiState {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry: Arc::new(registry),
        }
    }

    fn components(&self) -> Vec<ComponentManifest> {
        self.registry.list()
    }
}

pub fn router(registry: Registry) -> Router {
    let state = ApiState::new(registry);
    Router::new()
        .route("/health", get(health))
        .route("/v1/components", get(list_components))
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
