use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

use crate::{manifest::Permission, permission::PermissionSet};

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub status: String,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime is not implemented: {0:?}")]
    NotImplemented(RuntimeKind),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("invalid container identifier")]
    InvalidContainerId,
    #[error("runtime operation failed: {0}")]
    Operation(String),
}

#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    fn kind(&self) -> RuntimeKind;
    async fn health(&self) -> Result<RuntimeInfo, RuntimeError>;
}

/// Docker CLI adapter. It never invokes a shell and accepts only container IDs
/// (not arbitrary Docker arguments) for lifecycle operations.
#[derive(Debug, Clone)]
pub struct DockerRuntime {
    executable: String,
}

impl Default for DockerRuntime {
    fn default() -> Self {
        Self::new("docker")
    }
}

impl DockerRuntime {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
        }
    }

    async fn run(&self, args: &[&str]) -> Result<String, RuntimeError> {
        let output = Command::new(&self.executable)
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|error| {
                RuntimeError::Operation(format!("unable to launch Docker CLI: {error}"))
            })?;

        if !output.status.success() {
            return Err(RuntimeError::Operation(format!(
                "Docker command failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }

        String::from_utf8(output.stdout).map_err(|error| {
            RuntimeError::Operation(format!("Docker returned non-UTF-8 output: {error}"))
        })
    }

    pub async fn list_containers(&self) -> Result<Vec<ContainerSummary>, RuntimeError> {
        let output = self
            .run(&[
                "ps",
                "-a",
                "--no-trunc",
                "--format",
                "{{.ID}}\t{{.Names}}\t{{.State}}\t{{.Status}}",
            ])
            .await?;

        output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let fields: Vec<&str> = line.splitn(4, '\t').collect();
                if fields.len() != 4 {
                    return Err(RuntimeError::Operation(
                        "unexpected Docker container listing format".into(),
                    ));
                }
                Ok(ContainerSummary {
                    id: fields[0].to_owned(),
                    name: fields[1].to_owned(),
                    state: fields[2].to_owned(),
                    status: fields[3].to_owned(),
                })
            })
            .collect()
    }

    pub async fn start_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        Self::validate_container_id(id)?;
        self.run(&["start", id]).await?;
        Ok(())
    }

    pub async fn stop_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        Self::validate_container_id(id)?;
        self.run(&["stop", "--time", "10", id]).await?;
        Ok(())
    }

    fn require_container_permission(permissions: &PermissionSet) -> Result<(), RuntimeError> {
        if permissions.allows(&Permission::ContainerManagement) {
            Ok(())
        } else {
            Err(RuntimeError::PermissionDenied(
                "container_management permission has not been granted".into(),
            ))
        }
    }

    fn validate_container_id(id: &str) -> Result<(), RuntimeError> {
        if (12..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Ok(())
        } else {
            Err(RuntimeError::InvalidContainerId)
        }
    }
}

#[async_trait]
impl RuntimeAdapter for DockerRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
        match self.run(&["info", "--format", "{{.ServerVersion}}"]).await {
            Ok(version) => Ok(RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Available,
                detail: Some(format!("Docker Engine {}", version.trim())),
            }),
            Err(error) => Ok(RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Unavailable,
                detail: Some(error.to_string()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_hex_container_ids() {
        assert!(DockerRuntime::validate_container_id("not-a-container").is_err());
        assert!(DockerRuntime::validate_container_id("../../../etc").is_err());
    }

    #[test]
    fn accepts_full_container_id() {
        assert!(DockerRuntime::validate_container_id(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn requires_explicit_container_permission() {
        assert!(DockerRuntime::require_container_permission(&PermissionSet::default()).is_err());
        let mut permissions = PermissionSet::default();
        permissions.grant(Permission::ContainerManagement);
        assert!(DockerRuntime::require_container_permission(&permissions).is_ok());
    }
}
