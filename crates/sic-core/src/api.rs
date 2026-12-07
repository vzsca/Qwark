use axum::{Json, Router, extract::State, routing::get};
use std::sync::{Arc, RwLock};

use crate::{manifest::ComponentManifest, registry::Registry};

#[derive(Clone)]
pub struct ApiState {
    registry: Arc<RwLock<Registry>>,
}

impl ApiState {
    pub fn new(registry: Registry) -> Self {
        Self {
            registry: Arc::new(RwLock::new(registry)),
        }
    }

    fn components(&self) -> Vec<ComponentManifest> {
        self.registry
            .read()
            .map(|registry| registry.list())
            .unwrap_or_default()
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
