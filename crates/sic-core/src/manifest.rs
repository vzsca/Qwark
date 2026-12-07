use serde::{Deserialize, Serialize};

use crate::runtime::RuntimeKind;
use semver::Version;

pub const MANIFEST_API_VERSION: &str = "sic/v1";
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    Model,
    Tool,
    Skill,
    Plugin,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    FilesystemRead,
    FilesystemWrite,
    Network,
    ProcessExecution,
    ContainerManagement,
    VmManagement,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ComponentManifest {
    pub api_version: String,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub kind: ComponentKind,
    pub runtime: RuntimeKind,
    #[serde(default)]
    pub permissions: Vec<Permission>,
    /// Component IDs that must already be installed before this component.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

impl ComponentManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.api_version != MANIFEST_API_VERSION {
            return Err(format!(
                "unsupported api_version '{}'; expected '{}'",
                self.api_version, MANIFEST_API_VERSION
            ));
        }

        if !valid_id(&self.id) {
            return Err("id must start with a lowercase letter and contain only lowercase letters, digits or hyphens (max 64 characters)".into());
        }

        if self.name.trim().is_empty() || self.name.chars().count() > 128 {
            return Err("name must contain between 1 and 128 characters".into());
        }
        if Version::parse(&self.version).is_err() {
            return Err("version must be a valid semantic version".into());
        }
        if self.description.chars().count() > 2_000 {
            return Err("description must not exceed 2000 characters".into());
        }

        let mut permissions = self.permissions.clone();
        permissions.sort();
        permissions.dedup();
        if permissions.len() != self.permissions.len() {
            return Err("permissions must not contain duplicates".into());
        }

        let mut dependencies = self.dependencies.clone();
        for dependency in &dependencies {
            if !valid_id(dependency) {
                return Err(format!("invalid dependency component ID '{dependency}'"));
            }
            if dependency == &self.id {
                return Err("a component cannot depend on itself".into());
            }
        }
        dependencies.sort();
        dependencies.dedup();
        if dependencies.len() != self.dependencies.len() {
            return Err("dependencies must not contain duplicates".into());
        }

        Ok(())
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && id
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ComponentManifest {
        ComponentManifest {
            api_version: MANIFEST_API_VERSION.into(),
            id: "sample-tool".into(),
            name: "Sample tool".into(),
            version: "0.1.0".into(),
            description: "A manifest used by unit tests.".into(),
            kind: ComponentKind::Tool,
            runtime: RuntimeKind::Docker,
            permissions: vec![Permission::Network],
            dependencies: vec![],
        }
    }

    #[test]
    fn accepts_valid_manifest() {
        assert!(sample().validate().is_ok());
    }

    #[test]
    fn rejects_invalid_component_id() {
        let mut manifest = sample();
        manifest.id = "../unsafe".into();
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn rejects_self_dependency() {
        let mut manifest = sample();
        manifest.dependencies.push(manifest.id.clone());
        assert!(manifest.validate().is_err());
    }
}
