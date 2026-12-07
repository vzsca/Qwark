use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Docker,
    Podman,
    Native,
    VirtualMachine,
    Remote,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeHealth {
    Available,
    Unavailable,
    Degraded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub kind: RuntimeKind,
    pub health: RuntimeHealth,
    pub detail: Option<String>,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime is not implemented: {0:?}")]
    NotImplemented(RuntimeKind),
    #[error("runtime operation failed: {0}")]
    Operation(String),
}

/// Runtime adapters expose a common health contract.
/// Lifecycle operations will be added behind permission checks in the next stage.
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    fn kind(&self) -> RuntimeKind;
    async fn health(&self) -> Result<RuntimeInfo, RuntimeError>;
}
