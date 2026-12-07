use std::{
    collections::BTreeMap,
    fs, io,
    io::Read,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{
    file_security::{configure_no_follow, validate_regular_file},
    manifest::{ComponentManifest, MAX_MANIFEST_BYTES, parse_manifest},
};

#[derive(Debug, Clone)]
pub struct LoadIssue {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("failed to read component directory: {0}")]
    Io(#[from] io::Error),
    #[error("component '{0}' is already registered")]
    DuplicateId(String),
    #[error("invalid component manifest: {0}")]
    InvalidManifest(String),
}

#[derive(Debug, Default, Clone)]
pub struct Registry {
    components: BTreeMap<String, ComponentManifest>,
}

impl Registry {
    pub fn register(&mut self, manifest: ComponentManifest) -> Result<(), RegistryError> {
        manifest
            .validate()
            .map_err(RegistryError::InvalidManifest)?;

        if self.components.contains_key(&manifest.id) {
            return Err(RegistryError::DuplicateId(manifest.id));
        }

        self.components.insert(manifest.id.clone(), manifest);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&ComponentManifest> {
        self.components.get(id)
    }

    pub fn list(&self) -> Vec<ComponentManifest> {
        self.components.values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.components.len()
    }

    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }

    /// Loads one manifest from each immediate child directory.
    /// Invalid manifests are reported and skipped; they do not stop the registry.
    pub fn load_directory(&mut self, root: &Path) -> Result<Vec<LoadIssue>, RegistryError> {
        match fs::metadata(root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(RegistryError::InvalidManifest(
                    "component registry root must be a directory".into(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error.into()),
        }

        let mut issues = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }

            let directory = entry.path();
            let manifest_path = ["component.yaml", "component.yml"]
                .iter()
                .map(|name| directory.join(name))
                .find(|path| path.exists() || path.symlink_metadata().is_ok());

            let Some(manifest_path) = manifest_path else {
                continue;
            };

            let metadata = match fs::symlink_metadata(&manifest_path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    issues.push(LoadIssue {
                        path: manifest_path,
                        message: error.to_string(),
                    });
                    continue;
                }
            };
            if !metadata.file_type().is_file() {
                issues.push(LoadIssue {
                    path: manifest_path,
                    message: "manifest must be a regular file; symbolic links are not allowed"
                        .into(),
                });
                continue;
            }
            if metadata.len() > MAX_MANIFEST_BYTES {
                issues.push(LoadIssue {
                    path: manifest_path,
                    message: "manifest exceeds the 1 MiB size limit".into(),
                });
                continue;
            }

            let expected_id = entry.file_name().to_string_lossy().into_owned();
            let loaded = read_manifest_text(&manifest_path)
                .map_err(|message| LoadIssue {
                    path: manifest_path.clone(),
                    message,
                })
                .and_then(|contents| {
                    parse_manifest(&contents).map_err(|message| LoadIssue {
                        path: manifest_path.clone(),
                        message,
                    })
                })
                .and_then(|manifest| {
                    if manifest.id != expected_id {
                        return Err(LoadIssue {
                            path: manifest_path.clone(),
                            message: format!(
                                "manifest ID '{}' does not match component directory '{}'",
                                manifest.id, expected_id
                            ),
                        });
                    }
                    self.register(manifest).map_err(|error| LoadIssue {
                        path: manifest_path.clone(),
                        message: error.to_string(),
                    })
                });

            if let Err(issue) = loaded {
                issues.push(issue);
            }
        }

        Ok(issues)
    }
}

fn read_manifest_text(path: &Path) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("manifest must be a regular file; symbolic links are not allowed".into());
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err("manifest exceeds the 1 MiB size limit".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    configure_no_follow(&mut options);
    let file = options.open(path).map_err(|error| error.to_string())?;
    let opened_metadata =
        validate_regular_file(&file).map_err(|error| error.to_string())?;
    if opened_metadata.len() > MAX_MANIFEST_BYTES {
        return Err("manifest exceeds the 1 MiB size limit".into());
    }
    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("manifest exceeds the 1 MiB size limit".into());
    }
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest::{ComponentKind, ComponentManifest, MANIFEST_API_VERSION, Permission},
        runtime::RuntimeKind,
    };

    fn manifest(id: &str) -> ComponentManifest {
        ComponentManifest {
            api_version: MANIFEST_API_VERSION.into(),
            id: id.into(),
            name: "Test".into(),
            version: "0.1.0".into(),
            description: String::new(),
            kind: ComponentKind::Skill,
            runtime: RuntimeKind::Remote,
            permissions: vec![Permission::Network],
            dependencies: vec![],
        }
    }

    #[test]
    fn registers_and_lists_components() {
        let mut registry = Registry::default();
        registry.register(manifest("first-skill")).unwrap();
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.list()[0].id, "first-skill");
    }

    #[test]
    fn rejects_duplicate_ids() {
        let mut registry = Registry::default();
        registry.register(manifest("first-skill")).unwrap();
        assert!(matches!(
            registry.register(manifest("first-skill")),
            Err(RegistryError::DuplicateId(_))
        ));
    }
}
