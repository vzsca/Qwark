use serde::{Deserialize, Serialize};

use crate::runtime::RuntimeKind;
use semver::Version;

pub const MANIFEST_API_VERSION: &str = "qwark/v1";
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Reserved Core-owned component used for approved local inference workloads.
/// User-installed packages cannot replace this identity.
pub const INFERENCE_COMPONENT_ID: &str = "qwark-core-inference";

pub fn inference_component_manifest() -> ComponentManifest {
    ComponentManifest {
        api_version: MANIFEST_API_VERSION.into(),
        id: INFERENCE_COMPONENT_ID.into(),
        name: "Qwark Core Inference".into(),
        version: "0.1.0".into(),
        description: "Core-managed local model inference runtime.".into(),
        kind: ComponentKind::Model,
        runtime: RuntimeKind::Docker,
        permissions: vec![Permission::ContainerManagement],
        dependencies: Vec::new(),
    }
}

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

/// Parses and validates a bounded component manifest. YAML anchors and aliases
/// are intentionally rejected because component manifests do not need graph
/// references and alias expansion can amplify small inputs.
pub fn parse_manifest(input: &str) -> Result<ComponentManifest, String> {
    if input.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("manifest exceeds the 1 MiB size limit".into());
    }
    if contains_yaml_anchor_or_alias(input) {
        return Err("YAML anchors and aliases are not supported in component manifests".into());
    }
    let manifest: ComponentManifest =
        serde_yaml::from_str(input).map_err(|error| error.to_string())?;
    manifest.validate()?;
    Ok(manifest)
}

fn contains_yaml_anchor_or_alias(input: &str) -> bool {
    let mut single_quoted = false;
    let mut double_quoted = false;
    let mut escaped = false;
    let mut comment = false;
    let mut previous = None;
    let mut chars = input.chars().peekable();

    while let Some(character) = chars.next() {
        if comment {
            if character == '\n' {
                comment = false;
                previous = Some(character);
            }
            continue;
        }
        if double_quoted {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                double_quoted = false;
            }
            continue;
        }
        if single_quoted {
            if character == '\'' && chars.peek() == Some(&'\'') {
                chars.next();
            } else if character == '\'' {
                single_quoted = false;
            }
            continue;
        }
        if character == '"' {
            double_quoted = true;
            continue;
        }
        if character == '\'' {
            single_quoted = true;
            continue;
        }
        if character == '#' && previous.is_none_or(char::is_whitespace) {
            comment = true;
            continue;
        }
        let token_boundary = previous.is_none_or(|value: char| {
            value.is_whitespace() || matches!(value, '[' | '{' | ':' | ',' | '-')
        });
        if token_boundary
            && matches!(character, '&' | '*')
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric() || matches!(*next, '_' | '-'))
        {
            return true;
        }
        previous = Some(character);
    }
    false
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
    fn rejects_yaml_anchors_and_aliases() {
        let input = "api_version: qwark/v1\nid: sample-tool\nname: Sample\nversion: 0.1.0\ndescription: test\nkind: tool\nruntime: remote\npermissions: &perms [network]\ndependencies: *perms\n";
        assert!(
            parse_manifest(input)
                .unwrap_err()
                .contains("anchors and aliases")
        );
    }

    #[test]
    fn allows_anchor_characters_inside_quoted_text_and_comments() {
        let mut value = sample();
        value.description = "A * literal & description".into();
        let yaml = serde_yaml::to_string(&value).unwrap();
        assert!(parse_manifest(&yaml).is_ok());
        assert!(!contains_yaml_anchor_or_alias(
            "# &anchor and *alias are comments"
        ));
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
