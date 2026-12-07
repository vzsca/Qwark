use std::collections::BTreeSet;

use crate::manifest::{ComponentManifest, Permission};

/// Permissions granted by the local operator. Manifests only request permissions;
/// loading a manifest never changes this set.
#[derive(Debug, Clone, Default)]
pub struct PermissionSet {
    granted: BTreeSet<Permission>,
}

impl PermissionSet {
    pub(crate) fn grant(&mut self, permission: Permission) {
        self.granted.insert(permission);
    }

    #[allow(dead_code)]
    pub(crate) fn revoke(&mut self, permission: &Permission) {
        self.granted.remove(permission);
    }

    pub fn allows(&self, permission: &Permission) -> bool {
        self.granted.contains(permission)
    }

    pub fn authorize_manifest(&self, manifest: &ComponentManifest) -> Result<(), PermissionDenied> {
        let missing: Vec<String> = manifest
            .permissions
            .iter()
            .filter(|permission| !self.allows(permission))
            .map(|permission| format!("{permission:?}"))
            .collect();

        if missing.is_empty() {
            Ok(())
        } else {
            Err(PermissionDenied(missing))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("required permissions have not been granted: {0:?}")]
pub struct PermissionDenied(pub Vec<String>);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest::{ComponentKind, MANIFEST_API_VERSION},
        runtime::RuntimeKind,
    };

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
    fn manifest_requests_do_not_grant_permissions() {
        let grants = PermissionSet::default();
        assert!(grants.authorize_manifest(&manifest()).is_err());
    }

    #[test]
    fn every_requested_permission_must_be_granted() {
        let mut grants = PermissionSet::default();
        grants.grant(Permission::Network);
        assert!(grants.authorize_manifest(&manifest()).is_err());
        grants.grant(Permission::ContainerManagement);
        assert!(grants.authorize_manifest(&manifest()).is_ok());
    }
}
