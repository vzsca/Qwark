use std::sync::Arc;

use serde_json::{Value, json};

use crate::{
    approval::{ApprovalError, ApprovalQueue, ApprovedAction, PendingApproval},
    audit::{AuditEvent, AuditLog},
    manifest::Permission,
    permission_store::{PermissionStore, PermissionStoreError},
    runtime::{ContainerCreateSpec, ContainerRuntimeAdapter, ContainerSummary, RuntimeError},
};

#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error("permission store error: {0}")]
    PermissionStore(#[from] PermissionStoreError),
    #[error("approval error: {0}")]
    Approval(#[from] ApprovalError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("audit error: {0}")]
    Audit(#[from] crate::audit::AuditError),
    #[error("component has not been granted the required permission")]
    PermissionNotGranted,
    #[error("approval ticket does not match the requested operation")]
    ApprovalMismatch,
    #[error("approval ticket is missing, expired, pending or already consumed")]
    ApprovalUnavailable,
}

#[derive(Clone, Copy)]
enum LifecycleOperation {
    Start,
    Stop,
    Remove,
}

impl LifecycleOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start_container",
            Self::Stop => "stop_container",
            Self::Remove => "remove_container",
        }
    }

    fn payload(self, id: &str) -> Value {
        json!({
            "operation": self.as_str(),
            "container_id": id,
        })
    }
}

/// Authorization boundary between component requests and runtime adapters.
///
/// A component must already have a persistent permission grant and must obtain
/// a separate, explicit, one-time approval for every lifecycle mutation. The
/// exact operation payload is captured in the approval ticket and compared
/// before dispatch. Permissions are reloaded immediately before execution so
/// a revocation made after approval still blocks the operation.
pub struct RuntimeController {
    runtime: Arc<dyn ContainerRuntimeAdapter>,
    permissions: Arc<PermissionStore>,
    approvals: Arc<ApprovalQueue>,
    audit: AuditLog,
}

impl RuntimeController {
    pub fn new(
        runtime: Arc<dyn ContainerRuntimeAdapter>,
        permissions: Arc<PermissionStore>,
        approvals: Arc<ApprovalQueue>,
        audit: AuditLog,
    ) -> Self {
        Self {
            runtime,
            permissions,
            approvals,
            audit,
        }
    }

    pub async fn list_containers(&self) -> Result<Vec<ContainerSummary>, ControllerError> {
        Ok(self.runtime.list_containers().await?)
    }

    pub fn request_create(
        &self,
        component_id: &str,
        spec: &ContainerCreateSpec,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.ensure_grant(component_id)?;
        self.approvals
            .request(
                component_id,
                Permission::ContainerManagement,
                "Create a restricted Docker container",
                json!({"operation":"create_container","spec":spec}),
                ttl_ms,
            )
            .map_err(Into::into)
    }

    pub fn request_start(
        &self,
        component_id: &str,
        container_id: &str,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.request_lifecycle(
            component_id,
            LifecycleOperation::Start,
            container_id,
            ttl_ms,
        )
    }

    pub fn request_stop(
        &self,
        component_id: &str,
        container_id: &str,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.request_lifecycle(component_id, LifecycleOperation::Stop, container_id, ttl_ms)
    }

    pub fn request_remove(
        &self,
        component_id: &str,
        container_id: &str,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.request_lifecycle(
            component_id,
            LifecycleOperation::Remove,
            container_id,
            ttl_ms,
        )
    }

    fn request_lifecycle(
        &self,
        component_id: &str,
        operation: LifecycleOperation,
        container_id: &str,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.ensure_grant(component_id)?;
        self.approvals
            .request(
                component_id,
                Permission::ContainerManagement,
                &format!("{} container {container_id}", operation.as_str()),
                operation.payload(container_id),
                ttl_ms,
            )
            .map_err(Into::into)
    }

    pub fn approve(&self, approval_id: &str, actor: &str) -> Result<bool, ControllerError> {
        Ok(self.approvals.approve(approval_id, actor)?)
    }

    pub fn deny(&self, approval_id: &str, actor: &str) -> Result<bool, ControllerError> {
        Ok(self.approvals.deny(approval_id, actor)?)
    }

    pub async fn execute_create(
        &self,
        approval_id: &str,
        component_id: &str,
        spec: &ContainerCreateSpec,
    ) -> Result<String, ControllerError> {
        let expected = json!({"operation":"create_container","spec":spec});
        let approved = self.consume(approval_id, component_id, &expected)?;
        let permissions = self.current_grants(component_id)?;
        self.audit_execution_start(&approved, "create_container")?;
        match self.runtime.create_container(spec, &permissions).await {
            Ok(container_id) => {
                self.audit_execution_result(&approved, "create_container", "success")?;
                Ok(container_id)
            }
            Err(error) => {
                self.audit_execution_result(&approved, "create_container", "failure")?;
                Err(error.into())
            }
        }
    }

    pub async fn execute_start(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<(), ControllerError> {
        self.execute_lifecycle(
            approval_id,
            component_id,
            LifecycleOperation::Start,
            container_id,
        )
        .await
    }

    pub async fn execute_stop(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<(), ControllerError> {
        self.execute_lifecycle(
            approval_id,
            component_id,
            LifecycleOperation::Stop,
            container_id,
        )
        .await
    }

    pub async fn execute_remove(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<(), ControllerError> {
        self.execute_lifecycle(
            approval_id,
            component_id,
            LifecycleOperation::Remove,
            container_id,
        )
        .await
    }

    async fn execute_lifecycle(
        &self,
        approval_id: &str,
        component_id: &str,
        operation: LifecycleOperation,
        container_id: &str,
    ) -> Result<(), ControllerError> {
        let expected = operation.payload(container_id);
        let approved = self.consume(approval_id, component_id, &expected)?;
        let permissions = self.current_grants(component_id)?;
        self.audit_execution_start(&approved, operation.as_str())?;

        let result = match operation {
            LifecycleOperation::Start => {
                self.runtime
                    .start_container(container_id, &permissions)
                    .await
            }
            LifecycleOperation::Stop => {
                self.runtime
                    .stop_container(container_id, &permissions)
                    .await
            }
            LifecycleOperation::Remove => {
                self.runtime
                    .remove_container(container_id, &permissions)
                    .await
            }
        };

        match result {
            Ok(()) => {
                self.audit_execution_result(&approved, operation.as_str(), "success")?;
                Ok(())
            }
            Err(error) => {
                self.audit_execution_result(&approved, operation.as_str(), "failure")?;
                Err(error.into())
            }
        }
    }

    fn ensure_grant(&self, component_id: &str) -> Result<(), ControllerError> {
        self.current_grants(component_id).map(|_| ())
    }

    fn current_grants(
        &self,
        component_id: &str,
    ) -> Result<crate::permission::PermissionSet, ControllerError> {
        let permissions = self.permissions.permission_set_for(component_id)?;
        if !permissions.allows(&Permission::ContainerManagement) {
            return Err(ControllerError::PermissionNotGranted);
        }
        Ok(permissions)
    }

    fn consume(
        &self,
        approval_id: &str,
        component_id: &str,
        expected_payload: &Value,
    ) -> Result<ApprovedAction, ControllerError> {
        let approved = self
            .approvals
            .take_approved(approval_id)?
            .ok_or(ControllerError::ApprovalUnavailable)?;
        if approved.approval.component_id != component_id
            || approved.approval.permission != Permission::ContainerManagement
            || &approved.payload != expected_payload
        {
            return Err(ControllerError::ApprovalMismatch);
        }
        // Check the grant after consuming the ticket. A revoked grant must never
        // be bypassed by an approval issued while the grant was still active.
        self.ensure_grant(component_id)?;
        Ok(approved)
    }

    fn audit_execution_start(
        &self,
        approved: &ApprovedAction,
        operation: &str,
    ) -> Result<(), ControllerError> {
        self.audit.append(&AuditEvent::new(
            "runtime_action_started",
            Some(approved.approval.component_id.clone()),
            operation,
            "started",
            approved.approved_by.clone(),
            Some(approved.approval.id.clone()),
            "Approved runtime action dispatched with its captured payload",
        )?)?;
        Ok(())
    }

    fn audit_execution_result(
        &self,
        approved: &ApprovedAction,
        operation: &str,
        outcome: &str,
    ) -> Result<(), ControllerError> {
        self.audit.append(&AuditEvent::new(
            "runtime_action_completed",
            Some(approved.approval.component_id.clone()),
            operation,
            outcome,
            approved.approved_by.clone(),
            Some(approved.approval.id.clone()),
            "Runtime adapter returned from the approved action",
        )?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest::{ComponentKind, ComponentManifest, MANIFEST_API_VERSION},
        runtime::{RuntimeHealth, RuntimeInfo},
    };
    use async_trait::async_trait;
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "sic-controller-{name}-{}-{}.jsonl",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn manifest() -> ComponentManifest {
        ComponentManifest {
            api_version: MANIFEST_API_VERSION.into(),
            id: "controller-test".into(),
            name: "Controller test".into(),
            version: "1.0.0".into(),
            description: String::new(),
            kind: ComponentKind::Tool,
            runtime: crate::runtime::RuntimeKind::Docker,
            permissions: vec![Permission::ContainerManagement],
            dependencies: vec![],
        }
    }

    #[derive(Default)]
    struct FakeRuntime {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl crate::runtime::RuntimeAdapter for FakeRuntime {
        fn kind(&self) -> crate::runtime::RuntimeKind {
            crate::runtime::RuntimeKind::Docker
        }

        async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
            Ok(RuntimeInfo {
                kind: self.kind(),
                health: RuntimeHealth::Available,
                detail: None,
            })
        }
    }

    #[async_trait]
    impl ContainerRuntimeAdapter for FakeRuntime {
        async fn list_containers(&self) -> Result<Vec<ContainerSummary>, RuntimeError> {
            Ok(Vec::new())
        }

        async fn create_container(
            &self,
            _spec: &ContainerCreateSpec,
            permissions: &crate::permission::PermissionSet,
        ) -> Result<String, RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("create".into());
            Ok("0123456789ab".into())
        }

        async fn start_container(
            &self,
            _id: &str,
            permissions: &crate::permission::PermissionSet,
        ) -> Result<(), RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("start".into());
            Ok(())
        }

        async fn stop_container(
            &self,
            _id: &str,
            permissions: &crate::permission::PermissionSet,
        ) -> Result<(), RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("stop".into());
            Ok(())
        }

        async fn remove_container(
            &self,
            _id: &str,
            permissions: &crate::permission::PermissionSet,
        ) -> Result<(), RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("remove".into());
            Ok(())
        }
    }

    fn setup() -> (
        RuntimeController,
        Arc<FakeRuntime>,
        Arc<PermissionStore>,
        PathBuf,
        PathBuf,
    ) {
        let permission_path = path("permissions.json");
        let audit_path = path("audit.jsonl");
        let permissions = Arc::new(PermissionStore::open(&permission_path).unwrap());
        permissions.request(&manifest()).unwrap();
        permissions
            .approve("controller-test", Permission::ContainerManagement)
            .unwrap();
        let audit = AuditLog::open(&audit_path).unwrap();
        let approvals = Arc::new(ApprovalQueue::new(audit.clone()));
        let runtime = Arc::new(FakeRuntime::default());
        let controller =
            RuntimeController::new(runtime.clone(), permissions.clone(), approvals, audit);
        (
            controller,
            runtime,
            permissions,
            permission_path,
            audit_path,
        )
    }

    fn spec() -> ContainerCreateSpec {
        ContainerCreateSpec {
            name: "sic-test".into(),
            image: format!("example/test@sha256:{}", "a".repeat(64)),
            command: vec!["/app/run".into()],
        }
    }

    #[tokio::test]
    async fn mutation_requires_approval_and_exact_payload() {
        let (controller, runtime, _permissions, permission_path, audit_path) = setup();
        let request = controller
            .request_create("controller-test", &spec(), 60_000)
            .unwrap();
        assert!(matches!(
            controller
                .execute_create("wrong-id", "controller-test", &spec())
                .await,
            Err(ControllerError::ApprovalUnavailable)
        ));
        assert!(controller.approve(&request.id, "local_operator").unwrap());
        assert!(matches!(
            controller
                .execute_create(
                    &request.id,
                    "controller-test",
                    &ContainerCreateSpec {
                        name: "different".into(),
                        ..spec()
                    }
                )
                .await,
            Err(ControllerError::ApprovalMismatch)
        ));
        assert!(runtime.calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn approved_action_executes_once_and_is_audited() {
        let (controller, runtime, _permissions, permission_path, audit_path) = setup();
        let request = controller
            .request_start("controller-test", "0123456789ab", 60_000)
            .unwrap();
        assert!(controller.approve(&request.id, "local_operator").unwrap());
        controller
            .execute_start(&request.id, "controller-test", "0123456789ab")
            .await
            .unwrap();
        assert_eq!(*runtime.calls.lock().unwrap(), vec!["start"]);
        assert!(matches!(
            controller
                .execute_start(&request.id, "controller-test", "0123456789ab")
                .await,
            Err(ControllerError::ApprovalUnavailable)
        ));
        let audit = fs::read_to_string(&audit_path).unwrap();
        assert!(audit.contains("runtime_action_started"));
        assert!(audit.contains("runtime_action_completed"));
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn revoking_permission_after_approval_blocks_dispatch() {
        let (controller, runtime, permissions, permission_path, audit_path) = setup();
        let request = controller
            .request_stop("controller-test", "0123456789ab", 60_000)
            .unwrap();
        assert!(controller.approve(&request.id, "local_operator").unwrap());
        permissions
            .revoke("controller-test", &Permission::ContainerManagement)
            .unwrap();
        assert!(matches!(
            controller
                .execute_stop(&request.id, "controller-test", "0123456789ab")
                .await,
            Err(ControllerError::PermissionNotGranted)
        ));
        assert!(runtime.calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }
}
