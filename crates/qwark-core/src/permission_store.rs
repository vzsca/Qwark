use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

use crate::{
    audit::{AuditEvent, AuditLog},
    file_security::{configure_no_follow, restrict_file_permissions, validate_regular_file},
    manifest::{ComponentManifest, Permission, valid_id},
    permission::PermissionSet,
};

const MAX_STORE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PermissionStoreError {
    #[error("permission store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("permission store data is invalid: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("permission store is invalid: {0}")]
    InvalidStore(String),
    #[error("component ID is invalid")]
    InvalidComponentId,
    #[error("permission was not requested by this component")]
    PermissionNotRequested,
    #[error("permission store lock is poisoned")]
    LockPoisoned,
    #[error("permission audit failed: {0}")]
    Audit(#[from] crate::audit::AuditError),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct StoreData {
    #[serde(default)]
    requested: BTreeMap<String, BTreeSet<Permission>>,
    #[serde(default)]
    granted: BTreeMap<String, BTreeSet<Permission>>,
}

pub struct PermissionStore {
    path: PathBuf,
    data: Mutex<StoreData>,
    audit: AuditLog,
}

impl PermissionStore {
    /// Opens a local JSON permission database. Existing files must be regular,
    /// small, non-symlink files. On Unix they are owner-only; on Windows their
    /// protected DACL is restricted to the owner, Local System, and Administrators.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PermissionStoreError> {
        let path = Self::resolve_store_path(path.into())?;
        let audit_path = path.with_extension("audit.jsonl");
        let audit = AuditLog::open(audit_path)?;
        let _file_lock = Self::acquire_file_lock(&path)?;
        let data = match Self::read_store(&path)? {
            Some(data) => data,
            None => {
                let initial = StoreData::default();
                Self::write_atomic(&path, &initial)?;
                initial
            }
        };
        Ok(Self {
            path,
            data: Mutex::new(data),
            audit,
        })
    }

    fn resolve_store_path(path: PathBuf) -> Result<PathBuf, PermissionStoreError> {
        let file_name = path.file_name().ok_or_else(|| {
            PermissionStoreError::InvalidStore("permission store path must name a file".into())
        })?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Ok(parent.canonicalize()?.join(file_name))
    }

    fn acquire_file_lock(path: &Path) -> Result<File, PermissionStoreError> {
        use fs2::FileExt;
        let lock_path = path.with_extension("lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        configure_no_follow(&mut options);
        let file = options.open(&lock_path)?;
        let metadata = validate_regular_file(&file)?;
        if !metadata.is_file() {
            return Err(PermissionStoreError::InvalidStore(
                "permission lock path is not a regular file".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(PermissionStoreError::InvalidStore(
                    "permission lock file must be owner-only".into(),
                ));
            }
        }
        restrict_file_permissions(&lock_path)?;
        FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    fn read_store(path: &Path) -> Result<Option<StoreData>, PermissionStoreError> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(PermissionStoreError::InvalidStore(
                "store path must be a regular file, not a symlink".into(),
            ));
        }
        // Correct inherited or pre-existing Windows permissions before reading secrets.
        restrict_file_permissions(path)?;
        if metadata.len() > MAX_STORE_BYTES {
            return Err(PermissionStoreError::InvalidStore(
                "store exceeds the 1 MiB size limit".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(PermissionStoreError::InvalidStore(
                    "store permissions are too broad; expected owner-only access".into(),
                ));
            }
        }
        let mut options = OpenOptions::new();
        options.read(true);
        configure_no_follow(&mut options);
        let file = options.open(path)?;
        let opened_metadata = validate_regular_file(&file)?;
        if opened_metadata.len() > MAX_STORE_BYTES {
            return Err(PermissionStoreError::InvalidStore(
                "store exceeds the 1 MiB size limit".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if opened_metadata.permissions().mode() & 0o077 != 0 {
                return Err(PermissionStoreError::InvalidStore(
                    "store permissions are too broad; expected owner-only access".into(),
                ));
            }
        }
        let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
        file.take(MAX_STORE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(PermissionStoreError::InvalidStore(
                "store exceeds the 1 MiB size limit".into(),
            ));
        }
        let data: StoreData = serde_json::from_slice(&bytes)?;
        Self::validate_store(&data)?;
        Ok(Some(data))
    }

    fn validate_store(data: &StoreData) -> Result<(), PermissionStoreError> {
        for component_id in data.requested.keys().chain(data.granted.keys()) {
            if !valid_id(component_id) {
                return Err(PermissionStoreError::InvalidStore(
                    "permission store contains an invalid component ID".into(),
                ));
            }
        }
        for (component_id, granted) in &data.granted {
            let Some(requested) = data.requested.get(component_id) else {
                return Err(PermissionStoreError::InvalidStore(
                    "permission grants exist without a matching request record".into(),
                ));
            };
            if !granted.is_subset(requested) {
                return Err(PermissionStoreError::InvalidStore(
                    "permission store contains a grant that was never requested".into(),
                ));
            }
        }
        Ok(())
    }

    fn reload_locked(&self, data: &mut StoreData) -> Result<(), PermissionStoreError> {
        *data = Self::read_store(&self.path)?.unwrap_or_default();
        Ok(())
    }

    /// Records a component's requested permissions. This never grants them.
    pub fn request(&self, manifest: &ComponentManifest) -> Result<(), PermissionStoreError> {
        if !valid_id(&manifest.id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        manifest
            .validate()
            .map_err(PermissionStoreError::InvalidStore)?;
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let mut candidate = data.clone();
        let requested: BTreeSet<_> = manifest.permissions.iter().cloned().collect();
        candidate
            .requested
            .insert(manifest.id.clone(), requested.clone());
        if let Some(granted) = candidate.granted.get_mut(&manifest.id) {
            granted.retain(|permission| requested.contains(permission));
            if granted.is_empty() {
                candidate.granted.remove(&manifest.id);
            }
        }
        self.audit.append(&AuditEvent::new(
            "permission_request_attempted",
            Some(manifest.id.clone()),
            "permission_request",
            "synchronized",
            "component",
            None,
            "Component permission declaration synchronized; grants outside the current request were revoked",
        )?)?;
        self.persist(&candidate)?;
        *data = candidate;
        Ok(())
    }

    /// Reconciles persisted requests and grants with the currently installed
    /// component catalogue. Removed components lose all stored permissions;
    /// permissions no longer declared by a component are revoked.
    pub fn reconcile_components(
        &self,
        manifests: &[ComponentManifest],
    ) -> Result<(), PermissionStoreError> {
        let mut requested = BTreeMap::new();
        for manifest in manifests {
            if !valid_id(&manifest.id) {
                return Err(PermissionStoreError::InvalidComponentId);
            }
            manifest
                .validate()
                .map_err(PermissionStoreError::InvalidStore)?;
            let permissions = manifest.permissions.iter().cloned().collect();
            if requested.insert(manifest.id.clone(), permissions).is_some() {
                return Err(PermissionStoreError::InvalidStore(
                    "component catalogue contains duplicate IDs".into(),
                ));
            }
        }

        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;

        let mut candidate = data.clone();
        candidate.requested = requested;
        let current_requests = candidate.requested.clone();
        candidate.granted.retain(|component_id, granted| {
            let Some(declared) = current_requests.get(component_id) else {
                return false;
            };
            granted.retain(|permission| declared.contains(permission));
            !granted.is_empty()
        });

        if candidate == *data {
            return Ok(());
        }

        let component_count = candidate.requested.len();
        self.audit.append(&AuditEvent::new(
            "permission_registry_reconciled",
            None,
            "permission_reconcile",
            "synchronized",
            "local_core",
            None,
            format!(
                "Synchronized permission declarations for {component_count} installed components and removed stale or undeclared grants"
            ),
        )?)?;
        self.persist(&candidate)?;
        *data = candidate;
        Ok(())
    }

    /// Grants one permission only if the component explicitly requested it.
    #[allow(dead_code)]
    pub(crate) fn approve(
        &self,
        component_id: &str,
        permission: Permission,
    ) -> Result<(), PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let was_requested = data
            .requested
            .get(component_id)
            .is_some_and(|requested| requested.contains(&permission));
        if !was_requested {
            return Err(PermissionStoreError::PermissionNotRequested);
        }
        let mut candidate = data.clone();
        candidate
            .granted
            .entry(component_id.to_owned())
            .or_default()
            .insert(permission);
        self.audit.append(&AuditEvent::new(
            "permission_grant_attempted",
            Some(component_id.to_owned()),
            "permission_grant",
            "operator_approved",
            "local_operator",
            None,
            "Operator grant was durably requested for a previously declared permission",
        )?)?;
        self.persist(&candidate)?;
        *data = candidate;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn revoke(
        &self,
        component_id: &str,
        permission: &Permission,
    ) -> Result<bool, PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let mut candidate = data.clone();
        let removed = candidate
            .granted
            .get_mut(component_id)
            .is_some_and(|granted| granted.remove(permission));
        if removed {
            self.audit.append(&AuditEvent::new(
                "permission_revocation_attempted",
                Some(component_id.to_owned()),
                "permission_revoke",
                "operator_revoked",
                "local_operator",
                None,
                "Operator revocation was durably requested",
            )?)?;
            self.persist(&candidate)?;
            *data = candidate;
        }
        Ok(removed)
    }

    /// Removes every permission declaration and grant for an uninstalled component.
    /// Call before deleting the package directory so a failed filesystem removal
    /// cannot leave an installed package without its permissions.
    pub(crate) fn forget_component(&self, component_id: &str) -> Result<(), PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let mut candidate = data.clone();
        let existed = candidate.requested.remove(component_id).is_some()
            | candidate.granted.remove(component_id).is_some();
        if !existed {
            return Ok(());
        }
        self.audit.append(&AuditEvent::new(
            "permission_component_removed",
            Some(component_id.to_owned()),
            "permission_cleanup",
            "revoked",
            "local_operator",
            None,
            "All stored permission requests and grants were removed before component uninstall",
        )?)?;
        self.persist(&candidate)?;
        *data = candidate;
        Ok(())
    }

    pub fn permission_set_for(
        &self,
        component_id: &str,
    ) -> Result<PermissionSet, PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let mut set = PermissionSet::default();
        if let Some(granted) = data.granted.get(component_id) {
            for permission in granted {
                set.grant(permission.clone());
            }
        }
        Ok(set)
    }

    /// Permissions a component has declared in its manifest.
    pub fn requested_for(
        &self,
        component_id: &str,
    ) -> Result<Vec<Permission>, PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        Ok(data
            .requested
            .get(component_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default())
    }

    /// Permissions currently granted to a component.
    pub fn granted_for(&self, component_id: &str) -> Result<Vec<Permission>, PermissionStoreError> {
        if !valid_id(component_id) {
            return Err(PermissionStoreError::InvalidComponentId);
        }
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        Ok(data
            .granted
            .get(component_id)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default())
    }

    pub fn pending_requests(
        &self,
    ) -> Result<BTreeMap<String, Vec<Permission>>, PermissionStoreError> {
        let _file_lock = Self::acquire_file_lock(&self.path)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| PermissionStoreError::LockPoisoned)?;
        self.reload_locked(&mut data)?;
        let mut pending = BTreeMap::new();
        for (component_id, requested) in &data.requested {
            let granted = data.granted.get(component_id);
            let missing: Vec<_> = requested
                .iter()
                .filter(|permission| !granted.is_some_and(|set| set.contains(*permission)))
                .cloned()
                .collect();
            if !missing.is_empty() {
                pending.insert(component_id.clone(), missing);
            }
        }
        Ok(pending)
    }

    fn persist(&self, data: &StoreData) -> Result<(), PermissionStoreError> {
        Self::write_atomic(&self.path, data)
    }

    fn write_atomic(path: &Path, data: &StoreData) -> Result<(), PermissionStoreError> {
        let bytes = serde_json::to_vec_pretty(data)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(PermissionStoreError::InvalidStore(
                "serialized store exceeds the 1 MiB size limit".into(),
            ));
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path.file_name().ok_or_else(|| {
            PermissionStoreError::InvalidStore("store path must name a file".into())
        })?;
        // A unique staging name avoids a stale file from a crashed process
        // permanently blocking subsequent permission-store updates.
        let temporary = parent.join(format!(
            ".{}.{}.tmp",
            file_name.to_string_lossy(),
            uuid::Uuid::new_v4().simple()
        ));

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        restrict_file_permissions(&temporary)?;
        let write_result = (|| -> Result<(), std::io::Error> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, path)?;
            if let Ok(directory) = File::open(parent) {
                let _ = directory.sync_all();
            }
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ComponentKind, MANIFEST_API_VERSION};
    use crate::runtime::RuntimeKind;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn test_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "qwark-permissions-{}-{}.json",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn manifest() -> ComponentManifest {
        ComponentManifest {
            api_version: MANIFEST_API_VERSION.into(),
            id: "demo-tool".into(),
            name: "Demo".into(),
            version: "0.1.0".into(),
            description: String::new(),
            kind: ComponentKind::Tool,
            runtime: RuntimeKind::Docker,
            permissions: vec![Permission::Network, Permission::ContainerManagement],
            dependencies: vec![],
        }
    }

    #[test]
    fn requests_are_persisted_but_not_granted() {
        let path = test_path();
        {
            let store = PermissionStore::open(&path).unwrap();
            store.request(&manifest()).unwrap();
            assert!(
                !store
                    .permission_set_for("demo-tool")
                    .unwrap()
                    .allows(&Permission::Network)
            );
            assert_eq!(store.pending_requests().unwrap()["demo-tool"].len(), 2);
        }
        let reopened = PermissionStore::open(&path).unwrap();
        assert_eq!(reopened.pending_requests().unwrap()["demo-tool"].len(), 2);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn only_requested_permissions_can_be_approved_and_grants_survive_restart() {
        let path = test_path();
        {
            let store = PermissionStore::open(&path).unwrap();
            store.request(&manifest()).unwrap();
            assert!(matches!(
                store.approve("demo-tool", Permission::VmManagement),
                Err(PermissionStoreError::PermissionNotRequested)
            ));
            store.approve("demo-tool", Permission::Network).unwrap();
        }
        let reopened = PermissionStore::open(&path).unwrap();
        let grants = reopened.permission_set_for("demo-tool").unwrap();
        assert!(grants.allows(&Permission::Network));
        assert!(!grants.allows(&Permission::ContainerManagement));
        assert_eq!(
            reopened.pending_requests().unwrap()["demo-tool"],
            vec![Permission::ContainerManagement]
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn uninstall_cleanup_removes_requests_and_grants() {
        let path = test_path();
        let store = PermissionStore::open(&path).unwrap();
        store.request(&manifest()).unwrap();
        store.approve("demo-tool", Permission::Network).unwrap();
        store.forget_component("demo-tool").unwrap();
        assert!(
            !store
                .permission_set_for("demo-tool")
                .unwrap()
                .allows(&Permission::Network)
        );
        assert!(!store.pending_requests().unwrap().contains_key("demo-tool"));
        let reopened = PermissionStore::open(&path).unwrap();
        assert!(
            !reopened
                .permission_set_for("demo-tool")
                .unwrap()
                .allows(&Permission::Network)
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn reconciliation_removes_permissions_for_uninstalled_components() {
        let path = test_path();
        let store = PermissionStore::open(&path).unwrap();
        let component = manifest();
        store.request(&component).unwrap();
        store.approve("demo-tool", Permission::Network).unwrap();

        store.reconcile_components(&[]).unwrap();

        assert!(
            !store
                .permission_set_for("demo-tool")
                .unwrap()
                .allows(&Permission::Network)
        );
        assert!(store.pending_requests().unwrap().is_empty());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("audit.jsonl"));
    }

    #[test]
    fn reconciliation_revokes_permissions_removed_from_manifest() {
        let path = test_path();
        let store = PermissionStore::open(&path).unwrap();
        let component = manifest();
        store.request(&component).unwrap();
        store.approve("demo-tool", Permission::Network).unwrap();

        let mut updated = component;
        updated.permissions = vec![Permission::ContainerManagement];
        store.reconcile_components(&[updated]).unwrap();

        let grants = store.permission_set_for("demo-tool").unwrap();
        assert!(!grants.allows(&Permission::Network));
        assert!(!grants.allows(&Permission::ContainerManagement));
        assert_eq!(
            store.pending_requests().unwrap()["demo-tool"],
            vec![Permission::ContainerManagement]
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("audit.jsonl"));
    }

    #[test]
    fn reconciliation_is_idempotent_for_an_unchanged_catalogue() {
        let path = test_path();
        let store = PermissionStore::open(&path).unwrap();
        let component = manifest();
        store
            .reconcile_components(std::slice::from_ref(&component))
            .unwrap();
        let before = fs::read(&path).unwrap();
        store.reconcile_components(&[component]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("audit.jsonl"));
    }

    #[test]
    fn rejects_grants_that_were_never_requested() {
        let path = test_path();
        fs::write(
            &path,
            r#"{"requested":{"demo-tool":["network"]},"granted":{"demo-tool":["container_management"]}}"#,
        )
        .unwrap();
        assert!(matches!(
            PermissionStore::open(&path),
            Err(PermissionStoreError::InvalidStore(_))
        ));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("audit.jsonl"));
    }

    #[test]
    fn rejects_permission_records_with_invalid_component_ids() {
        let path = test_path();
        fs::write(
            &path,
            r#"{"requested":{"../outside":["network"]},"granted":{}}"#,
        )
        .unwrap();
        assert!(matches!(
            PermissionStore::open(&path),
            Err(PermissionStoreError::InvalidStore(_))
        ));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("audit.jsonl"));
    }

    #[test]
    fn revocation_is_persisted() {
        let path = test_path();
        let store = PermissionStore::open(&path).unwrap();
        store.request(&manifest()).unwrap();
        store.approve("demo-tool", Permission::Network).unwrap();
        assert!(store.revoke("demo-tool", &Permission::Network).unwrap());
        assert!(
            !store
                .permission_set_for("demo-tool")
                .unwrap()
                .allows(&Permission::Network)
        );
        let _ = fs::remove_file(path);
    }
}
