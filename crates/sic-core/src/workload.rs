//! Typed, fail-closed workload profiles for the application-owned services.
//!
//! These profiles are policy objects, not a Docker adapter. Host paths are
//! represented by logical source IDs and must be resolved by the Core.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadKind {
    Inference,
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSource {
    ModelArtifacts,
    MemoryVault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountAccess {
    ReadOnly,
    ReadWrite,
}

/// A logical mount request. source_id is not a path and cannot be passed
/// directly to Docker; Core must resolve it from its trusted storage map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataMount {
    pub source: DataSource,
    pub source_id: String,
    pub access: MountAccess,
    pub container_target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadProfile {
    pub kind: WorkloadKind,
    /// OCI image reference pinned to an immutable sha256 digest.
    pub image: String,
    pub mounts: Vec<DataMount>,
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids_limit: u32,
    pub read_only_rootfs: bool,
    pub no_new_privileges: bool,
    pub privileged: bool,
    pub published_ports: Vec<u16>,
    pub host_network: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkloadProfileError {
    #[error("image must be pinned to a valid sha256 digest")]
    MutableImage,
    #[error("resource limits must be non-zero")]
    InvalidResources,
    #[error("workload must use a read-only root filesystem")]
    WritableRootFilesystem,
    #[error("workload must enable no-new-privileges")]
    PrivilegeEscalationAllowed,
    #[error("privileged containers are forbidden")]
    Privileged,
    #[error("host networking is forbidden")]
    HostNetwork,
    #[error("published host ports are forbidden")]
    PublishedPorts,
    #[error("invalid or duplicate data mount")]
    InvalidMount,
    #[error("mount target does not match the service's fixed data directory")]
    InvalidMountTarget,
    #[error("inference workloads may only mount model artifacts read-only")]
    InferenceDataBoundary,
    #[error("memory workloads may only mount the memory vault read-write")]
    MemoryDataBoundary,
    #[error("workload is missing its required data mount")]
    MissingDataMount,
}

impl WorkloadProfile {
    /// Validate the service isolation contract before any Docker operation.
    /// Runtime-side enforcement and post-create inspection are still required.
    pub fn validate(&self) -> Result<(), WorkloadProfileError> {
        if !valid_digest_reference(&self.image) {
            return Err(WorkloadProfileError::MutableImage);
        }
        if self.cpu_millis == 0 || self.memory_bytes == 0 || self.pids_limit == 0 {
            return Err(WorkloadProfileError::InvalidResources);
        }
        if !self.read_only_rootfs {
            return Err(WorkloadProfileError::WritableRootFilesystem);
        }
        if !self.no_new_privileges {
            return Err(WorkloadProfileError::PrivilegeEscalationAllowed);
        }
        if self.privileged {
            return Err(WorkloadProfileError::Privileged);
        }
        if self.host_network {
            return Err(WorkloadProfileError::HostNetwork);
        }
        if !self.published_ports.is_empty() {
            return Err(WorkloadProfileError::PublishedPorts);
        }

        let expected_target = match self.kind {
            WorkloadKind::Inference => "/models",
            WorkloadKind::Memory => "/vault",
        };
        let mut sources = std::collections::BTreeSet::new();
        for mount in &self.mounts {
            if !valid_source_id(&mount.source_id)
                || mount.container_target != expected_target
                || !sources.insert(mount.source)
            {
                return Err(WorkloadProfileError::InvalidMount);
            }
        }

        match self.kind {
            WorkloadKind::Inference => {
                if self.mounts.iter().any(|mount| {
                    mount.source != DataSource::ModelArtifacts
                        || mount.access != MountAccess::ReadOnly
                }) {
                    return Err(WorkloadProfileError::InferenceDataBoundary);
                }
                if !self
                    .mounts
                    .iter()
                    .any(|mount| mount.source == DataSource::ModelArtifacts)
                {
                    return Err(WorkloadProfileError::MissingDataMount);
                }
            }
            WorkloadKind::Memory => {
                if self.mounts.iter().any(|mount| {
                    mount.source != DataSource::MemoryVault
                        || mount.access != MountAccess::ReadWrite
                }) {
                    return Err(WorkloadProfileError::MemoryDataBoundary);
                }
                if !self
                    .mounts
                    .iter()
                    .any(|mount| mount.source == DataSource::MemoryVault)
                {
                    return Err(WorkloadProfileError::MissingDataMount);
                }
            }
        }
        Ok(())
    }
}

fn valid_digest_reference(image: &str) -> bool {
    let Some((repository, digest)) = image.rsplit_once("@sha256:") else {
        return false;
    };
    !repository.is_empty()
        && repository.len() <= 255
        && repository.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || b"._/-:".contains(&byte)
        })
        && digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_source_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(kind: WorkloadKind, source: DataSource, access: MountAccess) -> WorkloadProfile {
        let target = match kind {
            WorkloadKind::Inference => "/models",
            WorkloadKind::Memory => "/vault",
        };
        WorkloadProfile {
            kind,
            image: format!("ghcr.io/example/service@sha256:{}", "a".repeat(64)),
            mounts: vec![DataMount {
                source,
                source_id: "managed-store".into(),
                access,
                container_target: target.into(),
            }],
            cpu_millis: 2_000,
            memory_bytes: 2 * 1024 * 1024 * 1024,
            pids_limit: 128,
            read_only_rootfs: true,
            no_new_privileges: true,
            privileged: false,
            published_ports: Vec::new(),
            host_network: false,
        }
    }

    #[test]
    fn inference_can_only_mount_read_only_model_artifacts() {
        assert!(
            profile(
                WorkloadKind::Inference,
                DataSource::ModelArtifacts,
                MountAccess::ReadOnly
            )
            .validate()
            .is_ok()
        );
        assert_eq!(
            profile(
                WorkloadKind::Inference,
                DataSource::MemoryVault,
                MountAccess::ReadWrite
            )
            .validate(),
            Err(WorkloadProfileError::InferenceDataBoundary)
        );
    }

    #[test]
    fn memory_can_only_mount_its_vault_read_write() {
        assert!(
            profile(
                WorkloadKind::Memory,
                DataSource::MemoryVault,
                MountAccess::ReadWrite
            )
            .validate()
            .is_ok()
        );
        assert_eq!(
            profile(
                WorkloadKind::Memory,
                DataSource::ModelArtifacts,
                MountAccess::ReadOnly
            )
            .validate(),
            Err(WorkloadProfileError::MemoryDataBoundary)
        );
    }

    #[test]
    fn rejects_mutable_images_and_unsafe_container_modes() {
        let mut value = profile(
            WorkloadKind::Inference,
            DataSource::ModelArtifacts,
            MountAccess::ReadOnly,
        );
        value.image = "ghcr.io/example/service:latest".into();
        assert_eq!(value.validate(), Err(WorkloadProfileError::MutableImage));

        let mut value = profile(
            WorkloadKind::Inference,
            DataSource::ModelArtifacts,
            MountAccess::ReadOnly,
        );
        value.privileged = true;
        assert_eq!(value.validate(), Err(WorkloadProfileError::Privileged));
    }

    #[test]
    fn rejects_host_ports_and_wrong_mount_targets() {
        let mut value = profile(
            WorkloadKind::Inference,
            DataSource::ModelArtifacts,
            MountAccess::ReadOnly,
        );
        value.published_ports.push(8080);
        assert_eq!(value.validate(), Err(WorkloadProfileError::PublishedPorts));

        let mut value = profile(
            WorkloadKind::Inference,
            DataSource::ModelArtifacts,
            MountAccess::ReadOnly,
        );
        value.mounts[0].container_target = "/".into();
        assert_eq!(value.validate(), Err(WorkloadProfileError::InvalidMount));
    }
}
