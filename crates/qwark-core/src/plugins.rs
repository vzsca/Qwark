//! Plugin management for the local API and UI.
//!
//! This layer wraps the file-based [`ComponentManager`] and the persistent
//! [`PermissionStore`]. Installing a plugin only records the permissions it
//! requests; granting them is a separate, approval-gated operation handled by
//! the runtime controller. Disabling a plugin revokes every grant it holds, so
//! a disabled plugin cannot act even if some other code path consults the
//! permission store directly.

use std::{fs, io, path::PathBuf, sync::Arc};

use serde::Serialize;
use thiserror::Error;

use crate::{
    manager::{ComponentManager, ComponentManagerError},
    manifest::{
        ComponentManifest, INFERENCE_COMPONENT_ID, Permission, inference_component_manifest,
        parse_manifest, valid_id,
    },
    permission_store::{PermissionStore, PermissionStoreError},
    storage::{AppStorage, StorageError},
};

const DISABLED_KEY: &str = "plugins.disabled";

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("{0}")]
    Manager(#[from] ComponentManagerError),
    #[error("{0}")]
    Permission(#[from] PermissionStoreError),
    #[error("{0}")]
    Storage(#[from] StorageError),
    #[error("filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid component manifest: {0}")]
    InvalidManifest(String),
    #[error("plugin '{0}' is not installed")]
    NotFound(String),
    #[error("plugin '{0}' is built in and cannot be changed")]
    BuiltIn(String),
    #[error("plugin '{0}' is disabled")]
    Disabled(String),
    #[error("plugin '{plugin}' did not request permission {permission:?}")]
    NotRequested {
        plugin: String,
        permission: Permission,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginInfo {
    pub manifest: ComponentManifest,
    pub builtin: bool,
    pub enabled: bool,
    pub requested: Vec<Permission>,
    pub granted: Vec<Permission>,
}

pub struct PluginService {
    manager: ComponentManager,
    permissions: Arc<PermissionStore>,
    storage: AppStorage,
}

impl PluginService {
    pub fn new(root: PathBuf, permissions: Arc<PermissionStore>, storage: AppStorage) -> Self {
        Self {
            manager: ComponentManager::new(root),
            permissions,
            storage,
        }
    }

    fn disabled_ids(&self) -> Result<Vec<String>, PluginError> {
        Ok(self
            .storage
            .get_setting(DISABLED_KEY)?
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default())
    }

    fn save_disabled(&self, ids: &[String]) -> Result<(), PluginError> {
        self.storage
            .set_setting(DISABLED_KEY, &serde_json::json!(ids))?;
        Ok(())
    }

    pub fn is_enabled(&self, id: &str) -> Result<bool, PluginError> {
        Ok(!self.disabled_ids()?.iter().any(|disabled| disabled == id))
    }

    fn info_for(
        &self,
        manifest: ComponentManifest,
        builtin: bool,
        disabled: &[String],
    ) -> Result<PluginInfo, PluginError> {
        Ok(PluginInfo {
            enabled: !disabled.contains(&manifest.id),
            requested: self.permissions.requested_for(&manifest.id)?,
            granted: self.permissions.granted_for(&manifest.id)?,
            manifest,
            builtin,
        })
    }

    pub fn list(&self) -> Result<Vec<PluginInfo>, PluginError> {
        let disabled = self.disabled_ids()?;
        let mut plugins = vec![self.info_for(inference_component_manifest(), true, &disabled)?];
        for (_, installed) in self.manager.list()? {
            if installed.manifest.id == INFERENCE_COMPONENT_ID {
                continue;
            }
            plugins.push(self.info_for(installed.manifest, false, &disabled)?);
        }
        Ok(plugins)
    }

    fn get(&self, id: &str) -> Result<PluginInfo, PluginError> {
        self.list()?
            .into_iter()
            .find(|plugin| plugin.manifest.id == id)
            .ok_or_else(|| PluginError::NotFound(id.to_owned()))
    }

    /// Installs a declarative plugin from manifest text. Packages that ship
    /// additional files are installed from a directory with the CLI.
    pub fn install_manifest(&self, yaml: &str) -> Result<PluginInfo, PluginError> {
        let manifest = parse_manifest(yaml).map_err(PluginError::InvalidManifest)?;
        if manifest.id == INFERENCE_COMPONENT_ID {
            return Err(PluginError::BuiltIn(manifest.id));
        }
        let root = self.manager.root();
        let parent = root.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "component root has no parent")
        })?;
        fs::create_dir_all(parent)?;
        let staging = parent.join(format!(".qwark-plugin-staging-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&staging)?;
        let outcome = (|| {
            fs::write(staging.join("component.yaml"), yaml)?;
            let installed = self.manager.install(&staging)?;
            self.permissions.request(&installed.manifest)?;
            Ok::<_, PluginError>(installed.manifest)
        })();
        let _ = fs::remove_dir_all(&staging);
        let manifest = outcome?;
        self.get(&manifest.id)
    }

    pub fn uninstall(&self, id: &str) -> Result<(), PluginError> {
        if id == INFERENCE_COMPONENT_ID {
            return Err(PluginError::BuiltIn(id.to_owned()));
        }
        self.manager
            .uninstall_with_permission_store(id, &self.permissions)?;
        let mut disabled = self.disabled_ids()?;
        disabled.retain(|entry| entry != id);
        self.save_disabled(&disabled)
    }

    /// Enables or disables a plugin. Disabling revokes all of its grants;
    /// re-enabling does not restore them and each must be approved again.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), PluginError> {
        if id == INFERENCE_COMPONENT_ID {
            return Err(PluginError::BuiltIn(id.to_owned()));
        }
        self.get(id)?;
        let mut disabled = self.disabled_ids()?;
        if enabled {
            disabled.retain(|entry| entry != id);
            return self.save_disabled(&disabled);
        }
        if !disabled.iter().any(|entry| entry == id) {
            disabled.push(id.to_owned());
        }
        self.save_disabled(&disabled)?;
        for permission in self.permissions.granted_for(id)? {
            self.permissions.revoke(id, &permission)?;
        }
        Ok(())
    }

    /// Checks that a permission grant may be requested for this plugin.
    pub fn ensure_can_grant(&self, id: &str, permission: &Permission) -> Result<(), PluginError> {
        if !valid_id(id) {
            return Err(PluginError::NotFound(id.to_owned()));
        }
        let plugin = self.get(id)?;
        if !plugin.enabled {
            return Err(PluginError::Disabled(id.to_owned()));
        }
        if !plugin.requested.contains(permission) {
            return Err(PluginError::NotRequested {
                plugin: id.to_owned(),
                permission: permission.clone(),
            });
        }
        Ok(())
    }

    pub fn revoke(&self, id: &str, permission: &Permission) -> Result<bool, PluginError> {
        self.get(id)?;
        Ok(self.permissions.revoke(id, permission)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::AppPaths;

    struct Fixture {
        root: PathBuf,
        service: PluginService,
        permissions: Arc<PermissionStore>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn fixture() -> Fixture {
        let root = std::env::temp_dir().join(format!("qwark-plugins-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let permissions = Arc::new(PermissionStore::open(root.join("permissions.json")).unwrap());
        let service = PluginService::new(root.join("components"), permissions.clone(), storage);
        Fixture {
            root,
            service,
            permissions,
        }
    }

    fn manifest(id: &str, deps: &str) -> String {
        format!(
            "api_version: qwark/v1\nid: {id}\nname: Demo\nversion: 0.1.0\ndescription: demo\nkind: plugin\nruntime: remote\npermissions: [network, filesystem_read]\ndependencies: {deps}\n"
        )
    }

    #[test]
    fn installs_lists_and_uninstalls_declarative_plugins() {
        let f = fixture();
        let info = f
            .service
            .install_manifest(&manifest("demo-plugin", "[]"))
            .unwrap();
        assert!(info.enabled && !info.builtin);
        assert_eq!(info.requested.len(), 2);
        assert!(info.granted.is_empty());

        let listed = f.service.list().unwrap();
        assert!(listed[0].builtin);
        assert!(listed.iter().any(|p| p.manifest.id == "demo-plugin"));
        assert!(matches!(
            f.service.install_manifest(&manifest("demo-plugin", "[]")),
            Err(PluginError::Manager(
                ComponentManagerError::AlreadyInstalled(_)
            ))
        ));

        f.service.uninstall("demo-plugin").unwrap();
        assert!(
            !f.service
                .list()
                .unwrap()
                .iter()
                .any(|p| p.manifest.id == "demo-plugin")
        );
        assert!(matches!(
            f.service.uninstall("demo-plugin"),
            Err(PluginError::Manager(ComponentManagerError::NotInstalled(_)))
        ));
        // No staging directories are left behind.
        let leftovers = fs::read_dir(&f.root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".qwark-plugin-staging")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn rejects_invalid_reserved_and_dependent_manifests() {
        let f = fixture();
        assert!(matches!(
            f.service.install_manifest("not: [valid"),
            Err(PluginError::InvalidManifest(_))
        ));
        assert!(matches!(
            f.service
                .install_manifest(&manifest(INFERENCE_COMPONENT_ID, "[]")),
            Err(PluginError::BuiltIn(_))
        ));
        assert!(matches!(
            f.service
                .install_manifest(&manifest("needs-base", "[base-plugin]")),
            Err(PluginError::Manager(
                ComponentManagerError::MissingDependency { .. }
            ))
        ));
        f.service
            .install_manifest(&manifest("base-plugin", "[]"))
            .unwrap();
        f.service
            .install_manifest(&manifest("needs-base", "[base-plugin]"))
            .unwrap();
        assert!(matches!(
            f.service.uninstall("base-plugin"),
            Err(PluginError::Manager(ComponentManagerError::InUse { .. }))
        ));
    }

    #[test]
    fn built_in_plugin_cannot_be_disabled_or_removed() {
        let f = fixture();
        assert!(matches!(
            f.service.set_enabled(INFERENCE_COMPONENT_ID, false),
            Err(PluginError::BuiltIn(_))
        ));
        assert!(matches!(
            f.service.uninstall(INFERENCE_COMPONENT_ID),
            Err(PluginError::BuiltIn(_))
        ));
    }

    #[test]
    fn disabling_revokes_grants_and_blocks_new_ones() {
        let f = fixture();
        f.service
            .install_manifest(&manifest("demo-plugin", "[]"))
            .unwrap();
        f.service
            .ensure_can_grant("demo-plugin", &Permission::Network)
            .unwrap();
        assert!(matches!(
            f.service
                .ensure_can_grant("demo-plugin", &Permission::ProcessExecution),
            Err(PluginError::NotRequested { .. })
        ));
        f.permissions
            .approve("demo-plugin", Permission::Network)
            .unwrap();
        assert_eq!(
            f.service.get("demo-plugin").unwrap().granted,
            vec![Permission::Network]
        );

        f.service.set_enabled("demo-plugin", false).unwrap();
        let info = f.service.get("demo-plugin").unwrap();
        assert!(!info.enabled);
        assert!(info.granted.is_empty());
        assert!(matches!(
            f.service
                .ensure_can_grant("demo-plugin", &Permission::Network),
            Err(PluginError::Disabled(_))
        ));

        f.service.set_enabled("demo-plugin", true).unwrap();
        assert!(f.service.get("demo-plugin").unwrap().granted.is_empty());
        f.service
            .ensure_can_grant("demo-plugin", &Permission::Network)
            .unwrap();
    }

    #[test]
    fn revoke_removes_one_grant() {
        let f = fixture();
        f.service
            .install_manifest(&manifest("demo-plugin", "[]"))
            .unwrap();
        f.permissions
            .approve("demo-plugin", Permission::Network)
            .unwrap();
        assert!(
            f.service
                .revoke("demo-plugin", &Permission::Network)
                .unwrap()
        );
        assert!(
            !f.service
                .revoke("demo-plugin", &Permission::Network)
                .unwrap()
        );
        assert!(matches!(
            f.service.revoke("ghost", &Permission::Network),
            Err(PluginError::NotFound(_))
        ));
    }
}
