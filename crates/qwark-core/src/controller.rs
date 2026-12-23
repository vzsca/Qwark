use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};

use crate::{
    approval::{ApprovalError, ApprovalQueue, ApprovedAction, PendingApproval},
    audit::{AuditEvent, AuditLog},
    manifest::Permission,
    permission_store::{PermissionStore, PermissionStoreError},
    resource_manager::{ResourceError, ResourceManager, ResourceRequest},
    runtime::{
        ContainerCreateSpec, ContainerRuntimeAdapter, ContainerSummary, DockerRuntime, RuntimeError,
    },
    storage::{AppStorage, ManagedContainerRecord, PendingContainerCreation, StorageError},
};

#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error("permission store error: {0}")]
    PermissionStore(#[from] PermissionStoreError),
    #[error("approval error: {0}")]
    Approval(#[from] ApprovalError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("model manager error: {0}")]
    ModelManager(#[from] crate::model_manager::ModelManagerError),
    #[error("model manager worker failed: {0}")]
    ModelManagerTask(tokio::task::JoinError),
    #[error("resource manager error: {0}")]
    Resource(#[from] ResourceError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("resource lease tracking lock is poisoned")]
    ResourceLeaseLockPoisoned,
    #[error("inference endpoint tracking lock is poisoned")]
    InferenceEndpointLockPoisoned,
    #[error("container has no active resource lease tracked by this core instance")]
    ResourceLeaseMissing,
    #[error("audit error: {0}")]
    Audit(#[from] crate::audit::AuditError),
    #[error("blocking audit task failed: {0}")]
    AuditTask(#[from] tokio::task::JoinError),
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
#[allow(dead_code)]
pub(crate) struct ExecutionResult<T> {
    pub value: T,
    pub audit_warning: Option<String>,
}

#[allow(dead_code)]
pub(crate) struct RuntimeController {
    runtime: Arc<dyn ContainerRuntimeAdapter>,
    permissions: Arc<PermissionStore>,
    approvals: Arc<ApprovalQueue>,
    audit: AuditLog,
    resources: Arc<ResourceManager>,
    storage: Option<AppStorage>,
    container_leases: Mutex<BTreeMap<String, String>>,
    inference_endpoints: Mutex<BTreeMap<String, String>>,
    model_containers: Mutex<BTreeMap<String, String>>,
}

#[allow(dead_code)]
impl RuntimeController {
    pub(crate) fn new(
        runtime: Arc<dyn ContainerRuntimeAdapter>,
        permissions: Arc<PermissionStore>,
        approvals: Arc<ApprovalQueue>,
        audit: AuditLog,
        resources: Arc<ResourceManager>,
    ) -> Self {
        Self {
            runtime,
            permissions,
            approvals,
            audit,
            resources,
            storage: None,
            container_leases: Mutex::new(BTreeMap::new()),
            inference_endpoints: Mutex::new(BTreeMap::new()),
            model_containers: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn with_storage(mut self, storage: AppStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Rebuild in-memory resource reservations and model ownership from the
    /// durable registry, but only for containers still present in Docker.
    /// Inference endpoints are intentionally not trusted across restarts; a
    /// verified start operation must repopulate them before chat can use them.
    pub(crate) async fn reconcile_managed_containers(&self) -> Result<(), ControllerError> {
        let Some(storage) = &self.storage else {
            return Ok(());
        };
        // Recover creates that reached Docker but were interrupted before
        // their container IDs could be committed to the managed registry.
        // An unavailable or unsupported runtime leaves the intent intact.
        for pending in storage.list_pending_container_creations()? {
            match self
                .runtime
                .find_container_by_approval(&pending.component_id, &pending.approval_id)
                .await
            {
                Ok(Some(container_id)) => {
                    let record = ManagedContainerRecord {
                        container_id: container_id.clone(),
                        component_id: pending.component_id.clone(),
                        model_id: pending.model_id.clone(),
                        resources: pending.resources,
                        created_at: String::new(),
                    };
                    storage.complete_pending_container_creation(&pending.approval_id, &record)?;
                    let pending_key = format!("pending:{}", pending.approval_id);
                    if let Some(lease_id) = self
                        .container_leases
                        .lock()
                        .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?
                        .remove(&pending_key)
                    {
                        self.resources.release(&lease_id)?;
                    }
                    tracing::info!(
                        component = %pending.component_id,
                        container = %container_id,
                        "Recovered a container from its durable create intent"
                    );
                }
                Ok(None) => {
                    storage.delete_pending_container_creation(&pending.approval_id)?;
                    let pending_key = format!("pending:{}", pending.approval_id);
                    if let Some(lease_id) = self
                        .container_leases
                        .lock()
                        .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?
                        .remove(&pending_key)
                    {
                        self.resources.release(&lease_id)?;
                    }
                }
                Err(error) => {
                    // The runtime could not tell us whether Docker completed
                    // the create. Reserve the requested capacity conservatively
                    // until a later startup can resolve the durable intent.
                    let pending_key = format!("pending:{}", pending.approval_id);
                    let already_tracked = self
                        .container_leases
                        .lock()
                        .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?
                        .contains_key(&pending_key);
                    if !already_tracked {
                        let lease = self.resources.restore(ResourceRequest {
                            component_id: pending.component_id.clone(),
                            resources: pending.resources,
                        })?;
                        self.container_leases
                            .lock()
                            .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?
                            .insert(pending_key, lease.id);
                    }
                    tracing::warn!(
                        component = %pending.component_id,
                        approval = %pending.approval_id,
                        error = %error,
                        "Could not reconcile a pending container creation; retaining its durable intent and resource reservation"
                    );
                }
            }
        }

        let records = storage.list_managed_containers()?;
        let mut containers_by_component = BTreeMap::new();
        for record in &records {
            if !containers_by_component.contains_key(&record.component_id) {
                let containers = match self.runtime.list_containers(&record.component_id).await {
                    Ok(containers) => Some(
                        containers
                            .into_iter()
                            .map(|container| container.id)
                            .collect::<std::collections::BTreeSet<_>>(),
                    ),
                    Err(error) => {
                        tracing::warn!(
                            component = %record.component_id,
                            error = %error,
                            "Could not inspect managed containers during startup; retaining durable reservations"
                        );
                        None
                    }
                };
                containers_by_component.insert(record.component_id.clone(), containers);
            }
        }

        // A model must resolve to exactly one managed container. Older or
        // manually edited registries may contain duplicate model ownership;
        // keep every container's resource lease, but leave that model offline
        // rather than selecting an arbitrary container based on row order.
        let mut model_candidates: BTreeMap<String, Option<String>> = BTreeMap::new();

        for record in records {
            let exists = match containers_by_component.get(&record.component_id) {
                Some(Some(ids)) => ids.contains(&record.container_id),
                // Docker may be unavailable at startup. Keep the durable record
                // and reservation; do not assume the container has disappeared.
                Some(None) => true,
                None => false,
            };
            if !exists {
                storage.delete_managed_container(&record.container_id)?;
                continue;
            }

            let mut container_leases = self
                .container_leases
                .lock()
                .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?;
            if !container_leases.contains_key(&record.container_id) {
                let lease = self.resources.restore(ResourceRequest {
                    component_id: record.component_id.clone(),
                    resources: record.resources,
                })?;
                container_leases.insert(record.container_id.clone(), lease.id);
            }
            drop(container_leases);
            if let Some(model_id) = record.model_id {
                match model_candidates.entry(model_id) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(Some(record.container_id));
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.insert(None);
                    }
                }
            }
        }

        {
            let mut model_containers = self
                .model_containers
                .lock()
                .map_err(|_| ControllerError::InferenceEndpointLockPoisoned)?;
            for (model_id, candidate) in model_candidates {
                if let Some(container_id) = candidate {
                    model_containers.insert(model_id, container_id);
                } else {
                    tracing::warn!(
                        model = %model_id,
                        "Multiple managed containers claim the same model; leaving model unavailable until ownership is repaired"
                    );
                }
            }
        }

        // Only the Docker adapter implements this operation. It removes
        // networks after verifying Qwark ownership and an explicit empty
        // attachment map; unavailable or unsupported runtimes fail closed.
        match self.runtime.cleanup_orphaned_inference_networks().await {
            Ok(removed) if removed > 0 => {
                tracing::info!(
                    count = removed,
                    "Removed orphaned Qwark inference networks during startup reconciliation"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "Could not clean orphaned inference networks; leaving runtime resources untouched"
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn list_containers(
        &self,
        component_id: &str,
    ) -> Result<Vec<ContainerSummary>, ControllerError> {
        self.ensure_grant_async(component_id).await?;
        Ok(self.runtime.list_containers(component_id).await?)
    }

    pub(crate) fn request_create(
        &self,
        component_id: &str,
        spec: &ContainerCreateSpec,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.ensure_grant(component_id)?;
        DockerRuntime::validate_create_spec(spec, component_id)?;
        let command = spec
            .command
            .iter()
            .map(|argument| format!("{argument:?}"))
            .collect::<Vec<_>>()
            .join(" ");
        let summary = format!(
            "Create container '{}' from image '{}' with CPU={}m, memory={} bytes, PIDs={}, command=[{}]",
            spec.name,
            spec.image,
            spec.resources.cpu_millis,
            spec.resources.memory_bytes,
            spec.resources.pids,
            command
        );
        self.approvals
            .request(
                component_id,
                Permission::ContainerManagement,
                &summary,
                json!({"operation":"create_container","spec":spec}),
                ttl_ms,
            )
            .map_err(Into::into)
    }

    pub(crate) fn request_inference_create(
        &self,
        component_id: &str,
        profile: &crate::workload::WorkloadProfile,
        model_id: &str,
        model_manager: &crate::model_manager::ModelManager,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.ensure_grant(component_id)?;
        profile.validate().map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!("invalid workload profile: {error}"))
        })?;
        if profile.kind != crate::workload::WorkloadKind::Inference {
            return Err(RuntimeError::InvalidContainerSpec(
                "only Inference profiles can be submitted to the inference approval flow".into(),
            )
            .into());
        }
        let model_source = profile
            .mounts
            .iter()
            .find(|mount| mount.source == crate::workload::DataSource::ModelArtifacts)
            .map(|mount| mount.source_id.as_str())
            .unwrap_or("invalid");
        if model_source != "managed-models" {
            return Err(RuntimeError::InvalidContainerSpec(
                "Inference workloads must use the Core-managed model catalogue".into(),
            )
            .into());
        }
        model_manager.model_file_path(model_id)?;
        let summary = format!(
            "Create stopped Inference workload from image '{}' using model '{}' from source '{}', CPU={}m, memory={} bytes, PIDs={}",
            profile.image,
            model_id,
            model_source,
            profile.cpu_millis,
            profile.memory_bytes,
            profile.pids_limit
        );
        self.approvals
            .request(
                component_id,
                Permission::ContainerManagement,
                &summary,
                json!({"operation":"create_inference_container","profile":profile,"model_id":model_id}),
                ttl_ms,
            )
            .map_err(Into::into)
    }

    pub(crate) fn request_start(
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

    pub(crate) fn request_stop(
        &self,
        component_id: &str,
        container_id: &str,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        self.request_lifecycle(component_id, LifecycleOperation::Stop, container_id, ttl_ms)
    }

    pub(crate) fn request_remove(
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
        DockerRuntime::validate_container_id(container_id)?;
        if matches!(operation, LifecycleOperation::Start)
            && !self.has_container_lease(container_id)?
        {
            return Err(ControllerError::ResourceLeaseMissing);
        }
        self.approvals
            .request(
                component_id,
                Permission::ContainerManagement,
                &format!("{} container {}", operation.as_str(), container_id),
                operation.payload(container_id),
                ttl_ms,
            )
            .map_err(Into::into)
    }

    /// Requests one-time approval to grant a declared permission to a plugin.
    /// The grant itself happens only in [`Self::execute_permission_grant`].
    pub(crate) fn request_permission_grant(
        &self,
        component_id: &str,
        permission: Permission,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ControllerError> {
        let payload = json!({"operation": "grant_permission", "permission": permission});
        self.approvals
            .request(
                component_id,
                permission.clone(),
                &format!("grant permission {permission:?} to component {component_id}"),
                payload,
                ttl_ms,
            )
            .map_err(Into::into)
    }

    pub(crate) async fn execute_permission_grant(
        &self,
        approval_id: &str,
        component_id: &str,
        permission: Permission,
    ) -> Result<ExecutionResult<()>, ControllerError> {
        let expected = json!({"operation": "grant_permission", "permission": permission});
        let approvals = self.approvals.clone();
        let id = approval_id.to_owned();
        let approved = tokio::task::spawn_blocking(move || approvals.take_approved(&id))
            .await??
            .ok_or(ControllerError::ApprovalUnavailable)?;
        if approved.approval.component_id != component_id
            || approved.approval.permission != permission
            || approved.payload != expected
        {
            return Err(ControllerError::ApprovalMismatch);
        }
        self.audit_execution_start(&approved, "grant_permission")
            .await?;
        let store = self.permissions.clone();
        let component = component_id.to_owned();
        tokio::task::spawn_blocking(move || store.approve(&component, permission)).await??;
        Ok(ExecutionResult {
            value: (),
            audit_warning: None,
        })
    }

    pub(crate) fn approve(
        &self,
        approval_id: &str,
        actor: &str,
        confirmation_code: &str,
    ) -> Result<bool, ControllerError> {
        Ok(self
            .approvals
            .approve(approval_id, actor, confirmation_code)?)
    }

    pub(crate) fn list_pending_approvals(&self) -> Result<Vec<PendingApproval>, ControllerError> {
        Ok(self.approvals.list_pending()?)
    }

    pub(crate) fn deny(&self, approval_id: &str, actor: &str) -> Result<bool, ControllerError> {
        Ok(self.approvals.deny(approval_id, actor)?)
    }

    pub(crate) async fn execute_create(
        &self,
        approval_id: &str,
        component_id: &str,
        spec: &ContainerCreateSpec,
    ) -> Result<ExecutionResult<String>, ControllerError> {
        let expected = json!({"operation":"create_container","spec":spec});
        let approved = self.consume(approval_id, component_id, &expected).await?;
        let permissions = self.current_grants_async(component_id).await?;
        let lease = self.resources.reserve(ResourceRequest {
            component_id: component_id.to_owned(),
            resources: spec.resources,
        })?;
        if let Err(error) = self
            .audit_execution_start(&approved, "create_container")
            .await
        {
            if let Err(release_error) = self.resources.release(&lease.id) {
                tracing::error!(
                    component = %component_id,
                    error = %release_error,
                    "Failed to release resource reservation after audit-start failure"
                );
            }
            return Err(error);
        }
        if let Err(error) = self.persist_pending_container_creation(
            &approved.approval.id,
            component_id,
            None,
            spec.resources,
        ) {
            if let Err(release_error) = self.resources.release(&lease.id) {
                tracing::error!(component = %component_id, error = %release_error, "Failed to release resource reservation after pending-create persistence failure");
            }
            let _ = self
                .audit_execution_result(&approved, "create_container", "failure")
                .await;
            return Err(error);
        }

        match self
            .runtime
            .create_container(spec, &permissions, component_id, &approved.approval.id)
            .await
        {
            Ok(container_id) => {
                let tracking = self
                    .container_leases
                    .lock()
                    .map_err(|_| ControllerError::ResourceLeaseLockPoisoned);
                match tracking {
                    Ok(mut leases) => {
                        leases.insert(container_id.clone(), lease.id.clone());
                    }
                    Err(_) => {
                        // The container exists, so retain its reservation rather
                        // than releasing capacity that may already be in use.
                        let warning = Some("container was created but its resource lease could not be indexed because the tracking lock is poisoned".to_owned());
                        let audit_warning = self
                            .audit_execution_result(&approved, "create_container", "success")
                            .await;
                        return Ok(ExecutionResult {
                            value: container_id,
                            audit_warning: audit_warning.or(warning),
                        });
                    }
                }
                let persistence_warning = self.persist_managed_container(
                    &approved.approval.id,
                    &container_id,
                    component_id,
                    None,
                    spec.resources,
                );
                let audit_warning = self
                    .audit_execution_result(&approved, "create_container", "success")
                    .await;
                Ok(ExecutionResult {
                    value: container_id,
                    audit_warning: audit_warning.or(persistence_warning),
                })
            }
            Err(error) => {
                if let Err(release_error) = self.resources.release(&lease.id) {
                    tracing::error!(
                        component = %component_id,
                        error = %release_error,
                        "Failed to release resource reservation after container creation failure"
                    );
                }
                if let Some(audit_warning) = self
                    .audit_execution_result(&approved, "create_container", "failure")
                    .await
                {
                    tracing::error!(
                        component = %component_id,
                        error = %audit_warning,
                        "Failed to record container creation failure in the audit log"
                    );
                }
                Err(error.into())
            }
        }
    }

    /// Execute an approved Inference creation using the selected model file
    /// resolved internally by ModelManager. A host path is never accepted
    /// from the approval payload or a component-controlled request.
    pub(crate) async fn execute_inference_create(
        &self,
        approval_id: &str,
        component_id: &str,
        profile: &crate::workload::WorkloadProfile,
        model_id: &str,
        model_manager: crate::model_manager::ModelManager,
    ) -> Result<ExecutionResult<String>, ControllerError> {
        let expected =
            json!({"operation":"create_inference_container","profile":profile,"model_id":model_id});
        let approved = self.consume(approval_id, component_id, &expected).await?;
        let permissions = self.current_grants_async(component_id).await?;
        // Resolve the model path only after consuming the exact approval ticket.
        // Filesystem work stays off Tokio workers; the runtime adapter revalidates
        // the canonical location immediately before mounting.
        let model_id_owned = model_id.to_owned();
        let model_file =
            tokio::task::spawn_blocking(move || model_manager.model_file_path(&model_id_owned))
                .await
                .map_err(ControllerError::ModelManagerTask)??;
        let lease = self.resources.reserve(ResourceRequest {
            component_id: component_id.to_owned(),
            resources: crate::resource_manager::ResourceVector {
                cpu_millis: u64::from(profile.cpu_millis),
                memory_bytes: profile.memory_bytes,
                storage_bytes: 0,
                pids: u64::from(profile.pids_limit),
                gpu_memory_bytes: 0,
            },
        })?;
        if let Err(error) = self
            .audit_execution_start(&approved, "create_inference_container")
            .await
        {
            if let Err(release_error) = self.resources.release(&lease.id) {
                tracing::error!(
                    component = %component_id,
                    error = %release_error,
                    "Failed to release inference resource reservation after audit-start failure"
                );
            }
            return Err(error);
        }
        let inference_resources = crate::resource_manager::ResourceVector {
            cpu_millis: u64::from(profile.cpu_millis),
            memory_bytes: profile.memory_bytes,
            storage_bytes: 0,
            pids: u64::from(profile.pids_limit),
            gpu_memory_bytes: 0,
        };
        if let Err(error) = self.persist_pending_container_creation(
            &approved.approval.id,
            component_id,
            Some(model_id),
            inference_resources,
        ) {
            if let Err(release_error) = self.resources.release(&lease.id) {
                tracing::error!(component = %component_id, error = %release_error, "Failed to release inference resource reservation after pending-create persistence failure");
            }
            let _ = self
                .audit_execution_result(&approved, "create_inference_container", "failure")
                .await;
            return Err(error);
        }

        match self
            .runtime
            .create_inference_container(
                profile,
                &model_file,
                &permissions,
                component_id,
                &approved.approval.id,
            )
            .await
        {
            Ok(container_id) => {
                let lease_tracked = match self.container_leases.lock() {
                    Ok(mut leases) => {
                        leases.insert(container_id.clone(), lease.id.clone());
                        true
                    }
                    Err(_) => false,
                };
                if !lease_tracked {
                    let warning = Some("inference container was created but its resource lease could not be indexed because the tracking lock is poisoned".to_owned());
                    let audit_warning = self
                        .audit_execution_result(&approved, "create_inference_container", "success")
                        .await;
                    return Ok(ExecutionResult {
                        value: container_id,
                        audit_warning: audit_warning.or(warning),
                    });
                }
                let mapping_warning = match self.model_containers.lock() {
                    Ok(mut models) => {
                        models.insert(model_id.to_owned(), container_id.clone());
                        None
                    }
                    Err(_) => Some(
                        "inference container was created but its model mapping could not be indexed because the tracking lock is poisoned"
                            .to_owned(),
                    ),
                };
                let persistence_warning = self.persist_managed_container(
                    &approved.approval.id,
                    &container_id,
                    component_id,
                    Some(model_id),
                    inference_resources,
                );
                let audit_warning = self
                    .audit_execution_result(&approved, "create_inference_container", "success")
                    .await;
                Ok(ExecutionResult {
                    value: container_id,
                    audit_warning: audit_warning.or(mapping_warning).or(persistence_warning),
                })
            }
            Err(error) => {
                if let Err(release_error) = self.resources.release(&lease.id) {
                    tracing::error!(
                        component = %component_id,
                        error = %release_error,
                        "Failed to release inference resource reservation after creation failure"
                    );
                }
                if let Some(audit_warning) = self
                    .audit_execution_result(&approved, "create_inference_container", "failure")
                    .await
                {
                    tracing::error!(
                        component = %component_id,
                        error = %audit_warning,
                        "Failed to record inference creation failure in the audit log"
                    );
                }
                Err(error.into())
            }
        }
    }

    pub(crate) async fn execute_start(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<ExecutionResult<()>, ControllerError> {
        self.execute_lifecycle(
            approval_id,
            component_id,
            LifecycleOperation::Start,
            container_id,
        )
        .await
    }

    pub(crate) async fn execute_stop(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<ExecutionResult<()>, ControllerError> {
        self.execute_lifecycle(
            approval_id,
            component_id,
            LifecycleOperation::Stop,
            container_id,
        )
        .await
    }

    pub(crate) async fn execute_remove(
        &self,
        approval_id: &str,
        component_id: &str,
        container_id: &str,
    ) -> Result<ExecutionResult<()>, ControllerError> {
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
    ) -> Result<ExecutionResult<()>, ControllerError> {
        let expected = operation.payload(container_id);
        let approved = self.consume(approval_id, component_id, &expected).await?;
        if matches!(operation, LifecycleOperation::Start)
            && !self.has_container_lease(container_id)?
        {
            return Err(ControllerError::ResourceLeaseMissing);
        }
        let permissions = self.current_grants_async(component_id).await?;
        self.audit_execution_start(&approved, operation.as_str())
            .await?;

        let result = match operation {
            LifecycleOperation::Start => {
                self.runtime
                    .start_container(container_id, &permissions, component_id)
                    .await
            }
            LifecycleOperation::Stop => self
                .runtime
                .stop_container(container_id, &permissions, component_id)
                .await
                .map(|()| None),
            LifecycleOperation::Remove => self
                .runtime
                .remove_container(container_id, &permissions, component_id)
                .await
                .map(|()| None),
        };

        match result {
            Ok(endpoint) => {
                match self.inference_endpoints.lock() {
                    Ok(mut endpoints) => match operation {
                        LifecycleOperation::Start => {
                            if let Some(endpoint) = endpoint {
                                endpoints.insert(container_id.to_owned(), endpoint);
                            } else {
                                endpoints.remove(container_id);
                            }
                        }
                        LifecycleOperation::Stop | LifecycleOperation::Remove => {
                            endpoints.remove(container_id);
                        }
                    },
                    Err(_) => {
                        tracing::error!(
                            container = %container_id,
                            "Lifecycle operation succeeded but inference endpoint tracking lock is poisoned"
                        );
                    }
                }
                let mut warning = None;
                if matches!(operation, LifecycleOperation::Remove) {
                    match self.model_containers.lock() {
                        Ok(mut models) => {
                            models.retain(|_, mapped_container| mapped_container != container_id);
                        }
                        Err(_) => {
                            warning = Some(
                                "container was removed but its model mapping could not be cleared because the tracking lock is poisoned"
                                    .into(),
                            );
                        }
                    }
                    match self.container_leases.lock() {
                        Ok(mut leases) => {
                            if let Some(lease_id) = leases.remove(container_id)
                                && let Err(error) = self.resources.release(&lease_id)
                            {
                                warning = Some(format!(
                                    "container was removed but its resource lease could not be released: {error}"
                                ));
                            }
                        }
                        Err(_) => {
                            warning = Some("container was removed but resource lease tracking is unavailable because its lock is poisoned".into());
                        }
                    }
                    if let Some(storage) = &self.storage
                        && let Err(error) = storage.delete_managed_container(container_id)
                    {
                        warning = Some(format!(
                            "container was removed but its durable registry entry could not be deleted: {error}"
                        ));
                    }
                }
                let audit_warning = self
                    .audit_execution_result(&approved, operation.as_str(), "success")
                    .await;
                Ok(ExecutionResult {
                    value: (),
                    audit_warning: audit_warning.or(warning),
                })
            }
            Err(error) => {
                if let Some(audit_warning) = self
                    .audit_execution_result(&approved, operation.as_str(), "failure")
                    .await
                {
                    tracing::error!(
                        component = %component_id,
                        operation = operation.as_str(),
                        error = %audit_warning,
                        "Failed to record runtime operation failure in the audit log"
                    );
                }
                Err(error.into())
            }
        }
    }

    /// Return the verified loopback endpoint for a started inference container.
    /// Endpoints are held only in memory and are cleared on stop or removal.
    pub(crate) fn inference_endpoint(
        &self,
        container_id: &str,
    ) -> Result<Option<String>, ControllerError> {
        Ok(self
            .inference_endpoints
            .lock()
            .map_err(|_| ControllerError::InferenceEndpointLockPoisoned)?
            .get(container_id)
            .cloned())
    }

    /// Resolve the currently running endpoint associated with a managed model.
    pub(crate) fn inference_container_for_model(
        &self,
        model_id: &str,
    ) -> Result<Option<String>, ControllerError> {
        Ok(self
            .model_containers
            .lock()
            .map_err(|_| ControllerError::InferenceEndpointLockPoisoned)?
            .get(model_id)
            .cloned())
    }

    pub(crate) fn inference_endpoint_for_model(
        &self,
        model_id: &str,
    ) -> Result<Option<String>, ControllerError> {
        let container_id = self
            .model_containers
            .lock()
            .map_err(|_| ControllerError::InferenceEndpointLockPoisoned)?
            .get(model_id)
            .cloned();
        match container_id {
            Some(container_id) => self.inference_endpoint(&container_id),
            None => Ok(None),
        }
    }

    fn persist_pending_container_creation(
        &self,
        approval_id: &str,
        component_id: &str,
        model_id: Option<&str>,
        resources: crate::resource_manager::ResourceVector,
    ) -> Result<(), ControllerError> {
        if let Some(storage) = &self.storage {
            storage.upsert_pending_container_creation(&PendingContainerCreation {
                approval_id: approval_id.to_owned(),
                component_id: component_id.to_owned(),
                model_id: model_id.map(str::to_owned),
                resources,
            })?;
        }
        Ok(())
    }

    fn persist_managed_container(
        &self,
        approval_id: &str,
        container_id: &str,
        component_id: &str,
        model_id: Option<&str>,
        resources: crate::resource_manager::ResourceVector,
    ) -> Option<String> {
        let storage = self.storage.as_ref()?;
        let record = ManagedContainerRecord {
            container_id: container_id.to_owned(),
            component_id: component_id.to_owned(),
            model_id: model_id.map(str::to_owned),
            resources,
            created_at: String::new(),
        };
        storage.complete_pending_container_creation(approval_id, &record).err().map(|error| {
            format!(
                "container was created but its ownership and resource reservation could not be persisted: {error}"
            )
        })
    }

    fn has_container_lease(&self, container_id: &str) -> Result<bool, ControllerError> {
        Ok(self
            .container_leases
            .lock()
            .map_err(|_| ControllerError::ResourceLeaseLockPoisoned)?
            .contains_key(container_id))
    }

    async fn current_grants_async(
        &self,
        component_id: &str,
    ) -> Result<crate::permission::PermissionSet, ControllerError> {
        let store = self.permissions.clone();
        let component_id = component_id.to_owned();
        let permissions =
            tokio::task::spawn_blocking(move || store.permission_set_for(&component_id)).await??;
        if !permissions.allows(&Permission::ContainerManagement) {
            return Err(ControllerError::PermissionNotGranted);
        }
        Ok(permissions)
    }

    async fn ensure_grant_async(&self, component_id: &str) -> Result<(), ControllerError> {
        self.current_grants_async(component_id).await.map(|_| ())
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

    async fn consume(
        &self,
        approval_id: &str,
        component_id: &str,
        expected_payload: &Value,
    ) -> Result<ApprovedAction, ControllerError> {
        let approvals = self.approvals.clone();
        let approval_id = approval_id.to_owned();
        let approved = tokio::task::spawn_blocking(move || approvals.take_approved(&approval_id))
            .await??
            .ok_or(ControllerError::ApprovalUnavailable)?;
        if approved.approval.component_id != component_id
            || approved.approval.permission != Permission::ContainerManagement
            || &approved.payload != expected_payload
        {
            return Err(ControllerError::ApprovalMismatch);
        }
        // Check the grant after consuming the ticket. A revoked grant must never
        // be bypassed by an approval issued while the grant was still active.
        self.ensure_grant_async(component_id).await?;
        Ok(approved)
    }

    async fn audit_execution_start(
        &self,
        approved: &ApprovedAction,
        operation: &str,
    ) -> Result<(), ControllerError> {
        let event = AuditEvent::new(
            "runtime_action_started",
            Some(approved.approval.component_id.clone()),
            operation,
            "started",
            approved.approved_by.clone(),
            Some(approved.approval.id.clone()),
            "Approved runtime action dispatched with its captured payload",
        )?
        .with_payload(&approved.payload)?;
        let audit = self.audit.clone();
        tokio::task::spawn_blocking(move || audit.append(&event)).await??;
        Ok(())
    }

    async fn audit_execution_result(
        &self,
        approved: &ApprovedAction,
        operation: &str,
        outcome: &str,
    ) -> Option<String> {
        let event = AuditEvent::new(
            "runtime_action_completed",
            Some(approved.approval.component_id.clone()),
            operation,
            outcome,
            approved.approved_by.clone(),
            Some(approved.approval.id.clone()),
            "Runtime adapter returned from the approved action",
        )
        .and_then(|event| event.with_payload(&approved.payload));
        let event = match event {
            Ok(event) => event,
            Err(error) => return Some(error.to_string()),
        };
        let audit = self.audit.clone();
        match tokio::task::spawn_blocking(move || audit.append(&event)).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(error) => Some(error.to_string()),
        }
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
            "qwark-controller-{name}-{}-{}.jsonl",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn approve_for_test(controller: &RuntimeController, approval_id: &str) -> bool {
        let code = controller
            .approvals
            .confirmation_code_for_test(approval_id)
            .expect("test approval should have a confirmation code");
        controller
            .approve(approval_id, "local_operator", &code)
            .expect("test approval should succeed")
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
        containers: Mutex<Vec<ContainerSummary>>,
        approval_containers: Mutex<BTreeMap<String, String>>,
        list_error: Mutex<bool>,
    }

    #[async_trait]
    impl crate::runtime::RuntimeAdapter for FakeRuntime {
        fn kind(&self) -> crate::runtime::RuntimeKind {
            crate::runtime::RuntimeKind::Docker
        }

        fn capabilities(&self) -> crate::runtime::RuntimeCapabilities {
            crate::runtime::RuntimeCapabilities::default()
        }

        async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
            Ok(RuntimeInfo {
                kind: self.kind(),
                health: RuntimeHealth::Available,
                capabilities: self.capabilities(),
                detail: None,
                diagnostic: None,
            })
        }
    }

    #[async_trait]
    impl ContainerRuntimeAdapter for FakeRuntime {
        async fn list_containers(
            &self,
            _component_id: &str,
        ) -> Result<Vec<ContainerSummary>, RuntimeError> {
            if *self.list_error.lock().unwrap() {
                return Err(RuntimeError::Operation("Docker is unavailable".into()));
            }
            Ok(self.containers.lock().unwrap().clone())
        }

        async fn find_container_by_approval(
            &self,
            _component_id: &str,
            approval_id: &str,
        ) -> Result<Option<String>, RuntimeError> {
            if *self.list_error.lock().unwrap() {
                return Err(RuntimeError::Operation("Docker is unavailable".into()));
            }
            Ok(self
                .approval_containers
                .lock()
                .unwrap()
                .get(approval_id)
                .cloned())
        }

        async fn create_container(
            &self,
            _spec: &ContainerCreateSpec,
            permissions: &crate::permission::PermissionSet,
            _component_id: &str,
            _approval_id: &str,
        ) -> Result<String, RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("create".into());
            Ok("0000000000000000000000000000000000000000000000000000000000000000".into())
        }

        async fn create_inference_container(
            &self,
            _profile: &crate::workload::WorkloadProfile,
            _model_directory: &std::path::Path,
            permissions: &crate::permission::PermissionSet,
            _component_id: &str,
            _approval_id: &str,
        ) -> Result<String, RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("create_inference".into());
            Ok("1111111111111111111111111111111111111111111111111111111111111111".into())
        }

        async fn start_container(
            &self,
            _id: &str,
            permissions: &crate::permission::PermissionSet,
            _component_id: &str,
        ) -> Result<Option<String>, RuntimeError> {
            if !permissions.allows(&Permission::ContainerManagement) {
                return Err(RuntimeError::PermissionDenied("missing grant".into()));
            }
            self.calls.lock().unwrap().push("start".into());
            Ok(Some("http://127.0.0.1:49152".into()))
        }

        async fn stop_container(
            &self,
            _id: &str,
            permissions: &crate::permission::PermissionSet,
            _component_id: &str,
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
            _component_id: &str,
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
        let resources = Arc::new(
            ResourceManager::new(crate::resource_manager::ResourceVector {
                cpu_millis: 8_000,
                memory_bytes: 8 * 1024 * 1024 * 1024,
                storage_bytes: 100 * 1024 * 1024 * 1024,
                pids: 4_096,
                gpu_memory_bytes: 0,
            })
            .unwrap(),
        );
        let controller = RuntimeController::new(
            runtime.clone(),
            permissions.clone(),
            approvals,
            audit,
            resources,
        );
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
            name: "qwark-test".into(),
            image: format!("example/test@sha256:{}", "a".repeat(64)),
            command: vec!["/app/run".into()],
            resources: crate::resource_manager::ResourceVector {
                cpu_millis: 1_000,
                memory_bytes: 512 * 1024 * 1024,
                storage_bytes: 0,
                pids: 128,
                gpu_memory_bytes: 0,
            },
        }
    }

    fn inference_profile() -> crate::workload::WorkloadProfile {
        crate::workload::WorkloadProfile {
            kind: crate::workload::WorkloadKind::Inference,
            image: format!("ghcr.io/example/inference@sha256:{}", "a".repeat(64)),
            mounts: vec![crate::workload::DataMount {
                source: crate::workload::DataSource::ModelArtifacts,
                source_id: "managed-models".into(),
                access: crate::workload::MountAccess::ReadOnly,
                container_target: "/model.gguf".into(),
            }],
            cpu_millis: 1_500,
            memory_bytes: 1024 * 1024 * 1024,
            pids_limit: 128,
            read_only_rootfs: true,
            no_new_privileges: true,
            privileged: false,
            published_ports: Vec::new(),
            host_network: false,
        }
    }

    #[tokio::test]
    async fn created_container_is_persisted_and_removed_from_registry() {
        let (controller, _runtime, _permissions, _permission_path, _audit_path) = setup();
        let paths =
            crate::storage::AppPaths::under(path("container-persistence").with_extension("data"))
                .unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let controller = controller.with_storage(storage.clone());

        let request = controller
            .request_create("controller-test", &spec(), 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        let created = controller
            .execute_create(&request.id, "controller-test", &spec())
            .await
            .unwrap();
        let container_id = created.value;
        let records = storage.list_managed_containers().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].container_id, container_id);
        assert_eq!(records[0].component_id, "controller-test");
        assert_eq!(records[0].resources, spec().resources);

        let remove = controller
            .request_remove("controller-test", &container_id, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &remove.id));
        controller
            .execute_remove(&remove.id, "controller-test", &container_id)
            .await
            .unwrap();
        assert!(storage.list_managed_containers().unwrap().is_empty());

        drop(controller);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
    }

    #[tokio::test]
    async fn docker_integration_recovers_pending_create_after_process_restart() {
        if std::env::var("QWARK_DOCKER_INTEGRATION").as_deref() != Ok("1") {
            return;
        }

        let is_child = std::env::var("QWARK_DOCKER_PROCESS_RESTART_CHILD").as_deref() == Ok("1");
        let (root, approval_id) = if is_child {
            (
                PathBuf::from(
                    std::env::var_os("QWARK_DOCKER_RESTART_ROOT")
                        .expect("process-restart test root must be configured"),
                ),
                std::env::var("QWARK_DOCKER_RESTART_APPROVAL")
                    .expect("process-restart approval ID must be configured"),
            )
        } else {
            let root = std::env::temp_dir().join(format!(
                "qwark-process-restart-{}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&root).expect("create process-restart test root");
            (root, format!("ap-{}", uuid::Uuid::new_v4().simple()))
        };
        let component_id = "qwark-ci";

        // The child process persists the create intent, asks the real Docker
        // Engine to create the labelled container, then exits without running
        // destructors or writing the returned container ID to SQLite.
        if is_child {
            let image = std::env::var("QWARK_DOCKER_INTEGRATION_IMAGE")
                .expect("Docker integration image digest must be configured");
            let paths = crate::storage::AppPaths::under(root).unwrap();
            let storage = AppStorage::open(&paths).unwrap();
            let requested_resources = spec().resources;
            storage
                .upsert_pending_container_creation(&PendingContainerCreation {
                    approval_id: approval_id.clone(),
                    component_id: component_id.into(),
                    model_id: Some("process-restart-model".into()),
                    resources: requested_resources,
                })
                .unwrap();

            let runtime = crate::runtime::DockerRuntime::default();
            let mut permissions = crate::permission::PermissionSet::default();
            permissions.grant(Permission::ContainerManagement);
            let mut create_spec = spec();
            create_spec.name = format!("qwark-process-restart-{}", uuid::Uuid::new_v4().simple());
            create_spec.image = image;
            runtime
                .create_container(&create_spec, &permissions, component_id, &approval_id)
                .await
                .unwrap();

            // Deliberately bypass Rust destructors to model an abrupt Core exit.
            std::process::exit(0);
        }

        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("controller::tests::docker_integration_recovers_pending_create_after_process_restart")
            .arg("--nocapture")
            .env("QWARK_DOCKER_PROCESS_RESTART_CHILD", "1")
            .env("QWARK_DOCKER_RESTART_ROOT", &root)
            .env("QWARK_DOCKER_RESTART_APPROVAL", &approval_id)
            .status()
            .expect("spawn child Core process");
        assert!(child.success(), "child Core process failed: {child}");

        // Reopening the same on-disk database in this fresh process proves
        // that recovery does not depend on the previous controller's memory.
        let paths = crate::storage::AppPaths::under(root.clone()).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        assert_eq!(storage.list_pending_container_creations().unwrap().len(), 1);

        let permissions = Arc::new(PermissionStore::open(root.join("permissions.json")).unwrap());
        let audit = AuditLog::open(root.join("audit.jsonl")).unwrap();
        let approvals = Arc::new(ApprovalQueue::new(audit.clone()));
        let resources = Arc::new(
            ResourceManager::new(crate::resource_manager::ResourceVector {
                cpu_millis: 8_000,
                memory_bytes: 8 * 1024 * 1024 * 1024,
                storage_bytes: 100 * 1024 * 1024 * 1024,
                pids: 4_096,
                gpu_memory_bytes: 0,
            })
            .unwrap(),
        );
        let runtime = Arc::new(crate::runtime::DockerRuntime::default());
        let runtime_adapter: Arc<dyn ContainerRuntimeAdapter> = runtime.clone();
        let restarted =
            RuntimeController::new(runtime_adapter, permissions, approvals, audit, resources)
                .with_storage(storage.clone());

        let reconciliation = restarted.reconcile_managed_containers().await;
        let recovered_id = runtime
            .find_container_by_approval(component_id, &approval_id)
            .await
            .expect("query Docker for the recovered container");

        // Clean up even when a reconciliation assertion fails.
        if let Some(container_id) = recovered_id.as_deref() {
            let mut permissions = crate::permission::PermissionSet::default();
            permissions.grant(Permission::ContainerManagement);
            runtime
                .remove_container(container_id, &permissions, component_id)
                .await
                .expect("remove process-restart fixture container");
        }

        reconciliation.expect("Core startup reconciliation should recover the container");
        let records = storage.list_managed_containers().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].container_id, recovered_id.unwrap());
        assert_eq!(
            records[0].model_id.as_deref(),
            Some("process-restart-model")
        );
        assert!(
            storage
                .list_pending_container_creations()
                .unwrap()
                .is_empty()
        );
        assert_eq!(restarted.resources.snapshot().unwrap().active_leases, 1);

        drop(restarted);
        drop(storage);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn startup_reconciliation_recovers_pending_container_creation_after_core_restart() {
        let (controller, runtime, permissions, permission_path, audit_path) = setup();
        let container_id = "f".repeat(64);
        let approval_id = "ap-0123456789abcdef0123456789abcdef";
        runtime.containers.lock().unwrap().push(ContainerSummary {
            id: container_id.clone(),
            name: "qwark-recovered".into(),
            state: "created".into(),
            status: "Created".into(),
        });
        runtime
            .approval_containers
            .lock()
            .unwrap()
            .insert(approval_id.into(), container_id.clone());

        let paths =
            crate::storage::AppPaths::under(path("pending-create-recovery").with_extension("data"))
                .unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let requested_resources = crate::resource_manager::ResourceVector {
            cpu_millis: 1_000,
            memory_bytes: 512 * 1024 * 1024,
            storage_bytes: 0,
            pids: 128,
            gpu_memory_bytes: 0,
        };
        storage
            .upsert_pending_container_creation(&PendingContainerCreation {
                approval_id: approval_id.into(),
                component_id: "controller-test".into(),
                model_id: Some("recovered-model".into()),
                resources: requested_resources,
            })
            .unwrap();

        // Simulate Core exiting after Docker created the container but before
        // the managed-container record was committed. Reopen SQLite and build
        // a fresh controller so no in-memory state can help the recovery.
        drop(controller);
        drop(storage);
        let storage = AppStorage::open(&paths).unwrap();
        assert_eq!(storage.list_pending_container_creations().unwrap().len(), 1);

        let audit = AuditLog::open(&audit_path).unwrap();
        let approvals = Arc::new(ApprovalQueue::new(audit.clone()));
        let resources = Arc::new(
            ResourceManager::new(crate::resource_manager::ResourceVector {
                cpu_millis: 8_000,
                memory_bytes: 8 * 1024 * 1024 * 1024,
                storage_bytes: 100 * 1024 * 1024 * 1024,
                pids: 4_096,
                gpu_memory_bytes: 0,
            })
            .unwrap(),
        );
        let restarted = RuntimeController::new(
            runtime.clone(),
            permissions.clone(),
            approvals,
            audit,
            resources,
        )
        .with_storage(storage.clone());

        *runtime.list_error.lock().unwrap() = true;
        restarted.reconcile_managed_containers().await.unwrap();
        assert_eq!(storage.list_pending_container_creations().unwrap().len(), 1);
        assert_eq!(restarted.resources.snapshot().unwrap().active_leases, 1);

        // Docker becomes available on a later reconciliation. The temporary
        // pending-intent lease must be transferred, not duplicated.
        *runtime.list_error.lock().unwrap() = false;
        restarted.reconcile_managed_containers().await.unwrap();

        let records = storage.list_managed_containers().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].container_id, container_id);
        assert_eq!(records[0].model_id.as_deref(), Some("recovered-model"));
        assert_eq!(records[0].resources, requested_resources);
        assert!(
            storage
                .list_pending_container_creations()
                .unwrap()
                .is_empty()
        );
        assert!(
            restarted
                .has_container_lease(&records[0].container_id)
                .unwrap()
        );
        assert_eq!(
            restarted
                .inference_container_for_model("recovered-model")
                .unwrap(),
            Some(records[0].container_id.clone())
        );

        // A repeated startup reconciliation must not double-reserve resources.
        restarted.reconcile_managed_containers().await.unwrap();
        assert_eq!(restarted.resources.snapshot().unwrap().active_leases, 1);

        // Also cover the other terminal outcome: Docker later confirms that
        // the interrupted create never produced a container. Its conservative
        // pending reservation must be released without disturbing the
        // reservation belonging to the recovered container.
        let missing_approval_id = "ap-fedcba9876543210fedcba9876543210";
        storage
            .upsert_pending_container_creation(&PendingContainerCreation {
                approval_id: missing_approval_id.into(),
                component_id: "controller-test".into(),
                model_id: None,
                resources: requested_resources,
            })
            .unwrap();
        *runtime.list_error.lock().unwrap() = true;
        restarted.reconcile_managed_containers().await.unwrap();
        assert_eq!(restarted.resources.snapshot().unwrap().active_leases, 2);
        *runtime.list_error.lock().unwrap() = false;
        restarted.reconcile_managed_containers().await.unwrap();
        assert!(
            storage
                .list_pending_container_creations()
                .unwrap()
                .is_empty()
        );
        assert_eq!(restarted.resources.snapshot().unwrap().active_leases, 1);

        drop(restarted);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
        let _ = std::fs::remove_file(permission_path);
        let _ = std::fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn startup_reconciliation_retains_unresolved_create_intents_when_docker_is_unavailable() {
        let (controller, runtime, _permissions, _permission_path, _audit_path) = setup();
        *runtime.list_error.lock().unwrap() = true;
        let approval_id = "ap-abcdef0123456789abcdef0123456789";
        let paths = crate::storage::AppPaths::under(
            path("pending-create-docker-offline").with_extension("data"),
        )
        .unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let resources = crate::resource_manager::ResourceVector {
            cpu_millis: 1_000,
            memory_bytes: 512 * 1024 * 1024,
            storage_bytes: 0,
            pids: 128,
            gpu_memory_bytes: 0,
        };
        storage
            .upsert_pending_container_creation(&PendingContainerCreation {
                approval_id: approval_id.into(),
                component_id: "controller-test".into(),
                model_id: Some("offline-model".into()),
                resources,
            })
            .unwrap();

        let controller = controller.with_storage(storage.clone());
        controller.reconcile_managed_containers().await.unwrap();

        assert_eq!(storage.list_pending_container_creations().unwrap().len(), 1);
        assert!(
            controller
                .has_container_lease(&format!("pending:{approval_id}"))
                .unwrap()
        );
        assert_eq!(controller.resources.snapshot().unwrap().active_leases, 1);

        drop(controller);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
    }

    #[tokio::test]
    async fn startup_reconciliation_restores_leases_and_discards_missing_containers() {
        let (controller, runtime, _permissions, _permission_path, _audit_path) = setup();
        let container_id = "a".repeat(64);
        runtime.containers.lock().unwrap().push(ContainerSummary {
            id: container_id.clone(),
            name: "qwark-inference".into(),
            state: "running".into(),
            status: "Up".into(),
        });

        let paths =
            crate::storage::AppPaths::under(path("reconcile").with_extension("data")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let resources = crate::resource_manager::ResourceVector {
            cpu_millis: 1_500,
            memory_bytes: 1024 * 1024 * 1024,
            storage_bytes: 0,
            pids: 128,
            gpu_memory_bytes: 0,
        };
        storage
            .upsert_managed_container(&ManagedContainerRecord {
                container_id: container_id.clone(),
                component_id: "controller-test".into(),
                model_id: Some("model-test".into()),
                resources,
                created_at: String::new(),
            })
            .unwrap();
        storage
            .upsert_managed_container(&ManagedContainerRecord {
                container_id: "b".repeat(64),
                component_id: "controller-test".into(),
                model_id: None,
                resources,
                created_at: String::new(),
            })
            .unwrap();

        let controller = controller.with_storage(storage.clone());
        controller.reconcile_managed_containers().await.unwrap();

        assert!(controller.has_container_lease(&container_id).unwrap());
        assert_eq!(
            controller
                .inference_container_for_model("model-test")
                .unwrap(),
            Some(container_id)
        );
        assert_eq!(
            controller
                .inference_endpoint_for_model("model-test")
                .unwrap(),
            None,
            "a stale loopback endpoint must not be trusted after a Core restart"
        );
        let records = storage.list_managed_containers().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].container_id, "a".repeat(64));

        drop(controller);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
    }

    #[tokio::test]
    async fn startup_reconciliation_does_not_guess_between_duplicate_model_owners() {
        let (controller, runtime, _permissions, _permission_path, _audit_path) = setup();
        let first_id = "d".repeat(64);
        let second_id = "e".repeat(64);
        runtime.containers.lock().unwrap().extend([
            ContainerSummary {
                id: first_id.clone(),
                name: "qwark-inference-first".into(),
                state: "running".into(),
                status: "Up".into(),
            },
            ContainerSummary {
                id: second_id.clone(),
                name: "qwark-inference-second".into(),
                state: "running".into(),
                status: "Up".into(),
            },
        ]);

        let paths = crate::storage::AppPaths::under(
            path("duplicate-model-reconcile").with_extension("data"),
        )
        .unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let resources = crate::resource_manager::ResourceVector {
            cpu_millis: 1_000,
            memory_bytes: 1024 * 1024 * 1024,
            storage_bytes: 0,
            pids: 128,
            gpu_memory_bytes: 0,
        };
        for container_id in [&first_id, &second_id] {
            storage
                .upsert_managed_container(&ManagedContainerRecord {
                    container_id: container_id.clone(),
                    component_id: "controller-test".into(),
                    model_id: Some("shared-model".into()),
                    resources,
                    created_at: String::new(),
                })
                .unwrap();
        }

        let controller = controller.with_storage(storage.clone());
        controller.reconcile_managed_containers().await.unwrap();

        assert!(controller.has_container_lease(&first_id).unwrap());
        assert!(controller.has_container_lease(&second_id).unwrap());
        assert_eq!(
            controller
                .inference_container_for_model("shared-model")
                .unwrap(),
            None,
            "ambiguous model ownership must not select an arbitrary container"
        );
        assert_eq!(storage.list_managed_containers().unwrap().len(), 2);

        drop(controller);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
    }

    #[tokio::test]
    async fn startup_reconciliation_retains_reservations_when_docker_is_unavailable() {
        let (controller, runtime, _permissions, _permission_path, _audit_path) = setup();
        *runtime.list_error.lock().unwrap() = true;
        let container_id = "c".repeat(64);
        let paths =
            crate::storage::AppPaths::under(path("docker-offline").with_extension("data")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_managed_container(&ManagedContainerRecord {
                container_id: container_id.clone(),
                component_id: "controller-test".into(),
                model_id: Some("offline-model".into()),
                resources: crate::resource_manager::ResourceVector {
                    cpu_millis: 1_000,
                    memory_bytes: 1024 * 1024 * 1024,
                    storage_bytes: 0,
                    pids: 128,
                    gpu_memory_bytes: 0,
                },
                created_at: String::new(),
            })
            .unwrap();

        let controller = controller.with_storage(storage.clone());
        controller.reconcile_managed_containers().await.unwrap();

        assert!(controller.has_container_lease(&container_id).unwrap());
        assert_eq!(
            controller
                .inference_container_for_model("offline-model")
                .unwrap(),
            Some(container_id)
        );
        assert_eq!(storage.list_managed_containers().unwrap().len(), 1);

        drop(controller);
        drop(storage);
        std::fs::remove_dir_all(paths.root).unwrap();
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
        assert!(approve_for_test(&controller, &request.id));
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
    async fn permission_grants_require_exact_one_time_approval() {
        let (controller, _runtime, permissions, permission_path, audit_path) = setup();
        let mut plugin = manifest();
        plugin.id = "grant-test".into();
        plugin.permissions = vec![Permission::Network];
        permissions.request(&plugin).unwrap();

        // Unapproved and unknown tickets cannot grant anything.
        let request = controller
            .request_permission_grant("grant-test", Permission::Network, 60_000)
            .unwrap();
        assert!(matches!(
            controller
                .execute_permission_grant(&request.id, "grant-test", Permission::Network)
                .await,
            Err(ControllerError::ApprovalUnavailable)
        ));

        // An approval for one permission cannot be replayed for another, and
        // is consumed even when the mismatch is detected.
        let request = controller
            .request_permission_grant("grant-test", Permission::Network, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        assert!(matches!(
            controller
                .execute_permission_grant(&request.id, "grant-test", Permission::ProcessExecution)
                .await,
            Err(ControllerError::ApprovalMismatch)
        ));
        assert!(permissions.granted_for("grant-test").unwrap().is_empty());

        // The exact approval grants once and cannot be reused.
        let request = controller
            .request_permission_grant("grant-test", Permission::Network, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        controller
            .execute_permission_grant(&request.id, "grant-test", Permission::Network)
            .await
            .unwrap();
        assert_eq!(
            permissions.granted_for("grant-test").unwrap(),
            vec![Permission::Network]
        );
        assert!(matches!(
            controller
                .execute_permission_grant(&request.id, "grant-test", Permission::Network)
                .await,
            Err(ControllerError::ApprovalUnavailable)
        ));

        // A permission the plugin never declared cannot be granted even with
        // a valid approval.
        let request = controller
            .request_permission_grant("grant-test", Permission::VmManagement, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        assert!(matches!(
            controller
                .execute_permission_grant(&request.id, "grant-test", Permission::VmManagement)
                .await,
            Err(ControllerError::PermissionStore(_))
        ));
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn inference_creation_requires_exact_approval_and_holds_resources() {
        let (controller, runtime, _permissions, permission_path, audit_path) = setup();
        let profile = inference_profile();
        let model_root = path("managed-models-root");
        let model_paths = crate::storage::AppPaths::under(model_root.join("app")).unwrap();
        let model_storage = crate::storage::AppStorage::open(&model_paths).unwrap();
        let model_manager =
            crate::model_manager::ModelManager::new(model_paths, model_storage.clone());
        let model_source = model_root.join("tiny.gguf");
        fs::write(
            &model_source,
            [b"GGUF".as_slice(), &2_u32.to_le_bytes(), &[0_u8; 16]].concat(),
        )
        .unwrap();
        let model = model_manager
            .import_gguf(&model_source, "Tiny test model", None)
            .unwrap();

        let mismatch_request = controller
            .request_inference_create(
                "controller-test",
                &profile,
                &model.id,
                &model_manager,
                60_000,
            )
            .unwrap();
        assert!(approve_for_test(&controller, &mismatch_request.id));
        assert!(matches!(
            controller
                .execute_inference_create(
                    &mismatch_request.id,
                    "controller-test",
                    &crate::workload::WorkloadProfile {
                        cpu_millis: 1_000,
                        ..profile.clone()
                    },
                    &model.id,
                    model_manager.clone(),
                )
                .await,
            Err(ControllerError::ApprovalMismatch)
        ));

        let model_mismatch_request = controller
            .request_inference_create(
                "controller-test",
                &profile,
                &model.id,
                &model_manager,
                60_000,
            )
            .unwrap();
        assert!(approve_for_test(&controller, &model_mismatch_request.id));
        assert!(matches!(
            controller
                .execute_inference_create(
                    &model_mismatch_request.id,
                    "controller-test",
                    &profile,
                    "different-model",
                    model_manager.clone(),
                )
                .await,
            Err(ControllerError::ApprovalMismatch)
        ));
        assert!(runtime.calls.lock().unwrap().is_empty());

        let request = controller
            .request_inference_create(
                "controller-test",
                &profile,
                &model.id,
                &model_manager,
                60_000,
            )
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        let container_id = controller
            .execute_inference_create(
                &request.id,
                "controller-test",
                &profile,
                &model.id,
                model_manager.clone(),
            )
            .await
            .unwrap()
            .value;
        assert_eq!(
            runtime.calls.lock().unwrap().as_slice(),
            &["create_inference".to_owned()]
        );
        assert_eq!(
            controller.inference_endpoint_for_model(&model.id).unwrap(),
            None
        );
        let start = controller
            .request_start("controller-test", &container_id, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &start.id));
        controller
            .execute_start(&start.id, "controller-test", &container_id)
            .await
            .unwrap();
        assert_eq!(
            controller
                .inference_endpoint_for_model(&model.id)
                .unwrap()
                .as_deref(),
            Some("http://127.0.0.1:49152")
        );
        let reserved = controller.resources.snapshot().unwrap();
        assert_eq!(reserved.reserved.cpu_millis, 1_500);
        assert_eq!(reserved.reserved.memory_bytes, 1024 * 1024 * 1024);
        assert_eq!(reserved.active_leases, 1);

        let remove = controller
            .request_remove("controller-test", &container_id, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &remove.id));
        controller
            .execute_remove(&remove.id, "controller-test", &container_id)
            .await
            .unwrap();
        assert_eq!(
            controller.inference_endpoint_for_model(&model.id).unwrap(),
            None
        );
        assert_eq!(controller.resources.snapshot().unwrap().active_leases, 0);

        drop(model_manager);
        drop(model_storage);
        let _ = fs::remove_dir_all(model_root);
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn create_reserves_resources_until_container_removal() {
        let (controller, runtime, _permissions, permission_path, audit_path) = setup();
        let create = controller
            .request_create("controller-test", &spec(), 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &create.id));
        let container_id = controller
            .execute_create(&create.id, "controller-test", &spec())
            .await
            .unwrap()
            .value;
        let reserved = controller.resources.snapshot().unwrap();
        assert_eq!(reserved.reserved.cpu_millis, 1_000);
        assert_eq!(reserved.reserved.memory_bytes, 512 * 1024 * 1024);
        assert_eq!(reserved.active_leases, 1);

        let remove = controller
            .request_remove("controller-test", &container_id, 60_000)
            .unwrap();
        assert!(approve_for_test(&controller, &remove.id));
        controller
            .execute_remove(&remove.id, "controller-test", &container_id)
            .await
            .unwrap();

        let released = controller.resources.snapshot().unwrap();
        assert_eq!(released.reserved.cpu_millis, 0);
        assert_eq!(released.reserved.memory_bytes, 0);
        assert_eq!(released.active_leases, 0);
        assert_eq!(*runtime.calls.lock().unwrap(), vec!["create", "remove"]);
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }

    #[tokio::test]
    async fn approved_action_executes_once_and_is_audited() {
        let (controller, runtime, _permissions, permission_path, audit_path) = setup();
        let lease = controller
            .resources
            .reserve(ResourceRequest {
                component_id: "controller-test".into(),
                resources: spec().resources,
            })
            .unwrap();
        controller.container_leases.lock().unwrap().insert(
            "0000000000000000000000000000000000000000000000000000000000000000".into(),
            lease.id,
        );
        let request = controller
            .request_start(
                "controller-test",
                "0000000000000000000000000000000000000000000000000000000000000000",
                60_000,
            )
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        controller
            .execute_start(
                &request.id,
                "controller-test",
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .await
            .unwrap();
        assert_eq!(*runtime.calls.lock().unwrap(), vec!["start"]);
        assert_eq!(
            controller
                .inference_endpoint(
                    "0000000000000000000000000000000000000000000000000000000000000000"
                )
                .unwrap()
                .as_deref(),
            Some("http://127.0.0.1:49152")
        );
        assert!(matches!(
            controller
                .execute_start(
                    &request.id,
                    "controller-test",
                    "0000000000000000000000000000000000000000000000000000000000000000"
                )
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
            .request_stop(
                "controller-test",
                "0000000000000000000000000000000000000000000000000000000000000000",
                60_000,
            )
            .unwrap();
        assert!(approve_for_test(&controller, &request.id));
        permissions
            .revoke("controller-test", &Permission::ContainerManagement)
            .unwrap();
        assert!(matches!(
            controller
                .execute_stop(
                    &request.id,
                    "controller-test",
                    "0000000000000000000000000000000000000000000000000000000000000000"
                )
                .await,
            Err(ControllerError::PermissionNotGranted)
        ));
        assert!(runtime.calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(permission_path);
        let _ = fs::remove_file(audit_path);
    }
}
