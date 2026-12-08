use std::{
    collections::{BTreeMap, VecDeque},
    io::IsTerminal,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    audit::{AuditEvent, AuditLog},
    manifest::{Permission, valid_id},
};

const MAX_APPROVAL_TTL_MS: u64 = 15 * 60 * 1000;
const MAX_PENDING_GLOBAL: usize = 1_024;
const MAX_PENDING_PER_COMPONENT: usize = 32;
const MAX_REQUESTS_PER_MINUTE_PER_COMPONENT: usize = 40;
const MAX_REQUESTS_PER_MINUTE_GLOBAL: usize = 200;

#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("approval queue lock is poisoned")]
    LockPoisoned,
    #[error("invalid approval request: {0}")]
    InvalidRequest(String),
    #[error("approval audit logging failed: {0}")]
    Audit(#[from] crate::audit::AuditError),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct PendingApproval {
    pub id: String,
    pub component_id: String,
    pub permission: Permission,
    pub summary: String,
    pub requested_at_unix_ms: u128,
    pub expires_at_unix_ms: u128,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovedAction {
    pub approval: PendingApproval,
    pub approved_by: String,
    /// The exact payload captured when approval was requested. Callers must execute
    /// this stored value, never a replacement payload supplied after approval.
    pub payload: Value,
}

#[derive(Debug, Clone)]
struct ApprovalRecord {
    approval: PendingApproval,
    payload: Value,
    approved_by: Option<String>,
    confirmation_hash: [u8; 32],
    #[cfg(test)]
    confirmation_code: String,
    processing: bool,
    expires_at: Instant,
}


fn terminal_approval_notice(
    stderr_is_terminal: bool,
    approval_id: &str,
    component_id: &str,
    confirmation_code: &str,
) -> Option<String> {
    stderr_is_terminal.then(|| {
        format!(
            "OUT-OF-BAND APPROVAL REQUIRED — enter this code in the local Qwark operator interface\\nApproval: {approval_id}\\nComponent: {component_id}\\nConfirmation code: {confirmation_code}"
        )
    })
}

#[allow(dead_code)]
pub(crate) struct ApprovalQueue {
    pending: Mutex<BTreeMap<String, ApprovalRecord>>,
    request_history: Mutex<BTreeMap<String, VecDeque<Instant>>>,
    audit: AuditLog,
}

#[allow(dead_code)]
impl ApprovalQueue {
    pub(crate) fn new(audit: AuditLog) -> Self {
        Self {
            pending: Mutex::new(BTreeMap::new()),
            request_history: Mutex::new(BTreeMap::new()),
            audit,
        }
    }

    /// Creates an in-memory, expiring approval request. Requests are never auto-approved.
    /// Pending approvals are intentionally discarded when the core process exits.
    pub(crate) fn request(
        &self,
        component_id: &str,
        permission: Permission,
        summary: &str,
        payload: Value,
        ttl_ms: u64,
    ) -> Result<PendingApproval, ApprovalError> {
        if !valid_id(component_id)
            || summary.trim().is_empty()
            || summary.len() > 16 * 1024
            || ttl_ms == 0
            || ttl_ms > MAX_APPROVAL_TTL_MS
        {
            return Err(ApprovalError::InvalidRequest(
                "component ID, summary or expiry is invalid (maximum expiry is 15 minutes)".into(),
            ));
        }
        let now_instant = Instant::now();
        {
            let mut history = self
                .request_history
                .lock()
                .map_err(|_| ApprovalError::LockPoisoned)?;
            history.retain(|_, requests| {
                requests.retain(|requested_at| {
                    now_instant.duration_since(*requested_at) < Duration::from_secs(60)
                });
                !requests.is_empty()
            });
            let global_count: usize = history.values().map(VecDeque::len).sum();
            let requests = history.entry(component_id.to_owned()).or_default();
            if requests.len() >= MAX_REQUESTS_PER_MINUTE_PER_COMPONENT
                || global_count >= MAX_REQUESTS_PER_MINUTE_GLOBAL
            {
                return Err(ApprovalError::InvalidRequest(
                    "approval request rate limit reached".into(),
                ));
            }
            requests.push_back(now_instant);
        }

        let now = now_ms();
        let expiry = now_instant + Duration::from_millis(ttl_ms);
        let id = format!("ap-{}", uuid::Uuid::new_v4().simple());
        let confirmation_code = uuid::Uuid::new_v4().simple().to_string();
        let confirmation_hash: [u8; 32] = Sha256::digest(confirmation_code.as_bytes()).into();
        let approval = PendingApproval {
            id: id.clone(),
            component_id: component_id.to_owned(),
            permission,
            summary: summary.to_owned(),
            requested_at_unix_ms: now,
            expires_at_unix_ms: now + u128::from(ttl_ms),
        };

        {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| ApprovalError::LockPoisoned)?;
            pending.retain(|_, record| Instant::now() < record.expires_at);
            let component_pending = pending
                .values()
                .filter(|record| record.approval.component_id == component_id)
                .count();
            if pending.len() >= MAX_PENDING_GLOBAL || component_pending >= MAX_PENDING_PER_COMPONENT
            {
                return Err(ApprovalError::InvalidRequest("approval queue capacity reached; wait for pending requests to expire or be resolved".into()));
            }
            pending.insert(
                id.clone(),
                ApprovalRecord {
                    approval: approval.clone(),
                    payload: payload.clone(),
                    approved_by: None,
                    confirmation_hash,
                    #[cfg(test)]
                    confirmation_code: confirmation_code.clone(),
                    processing: true,
                    expires_at: expiry,
                },
            );
        }

        let audit_result = AuditEvent::new(
            "action_approval_requested",
            Some(component_id.to_owned()),
            "sensitive_action",
            "pending",
            "component",
            Some(id.clone()),
            "A sensitive action is awaiting explicit operator approval",
        )
        .and_then(|event| event.with_payload(&payload))
        .and_then(|event| self.audit.append(&event));
        if let Err(error) = audit_result {
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&id);
            }
            return Err(error.into());
        }

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ApprovalError::LockPoisoned)?;
        if let Some(record) = pending.get_mut(&id) {
            record.processing = false;
        }
        if let Some(notice) = terminal_approval_notice(
            std::io::stderr().is_terminal(),
            &id,
            component_id,
            &confirmation_code,
        ) {
            eprintln!("{notice}");
        } else {
            tracing::warn!(
                approval_id = %id,
                "Approval code withheld because Core stderr is not an interactive terminal"
            );
        }
        Ok(approval)
    }

    #[cfg(test)]
    pub(crate) fn confirmation_code_for_test(&self, id: &str) -> Option<String> {
        self.pending
            .lock()
            .ok()?
            .get(id)
            .map(|record| record.confirmation_code.clone())
    }

    pub(crate) fn approve(
        &self,
        id: &str,
        actor: &str,
        confirmation_code: &str,
    ) -> Result<bool, ApprovalError> {
        if actor.trim().is_empty() || actor.len() > 128 {
            return Err(ApprovalError::InvalidRequest(
                "invalid approval actor".into(),
            ));
        }
        if confirmation_code.is_empty() || confirmation_code.len() > 64 {
            return Ok(false);
        }
        let supplied_hash: [u8; 32] = Sha256::digest(confirmation_code.as_bytes()).into();
        let (component_id, payload, expired) = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| ApprovalError::LockPoisoned)?;
            let Some(record) = pending.get_mut(id) else {
                return Ok(false);
            };
            if record.processing
                || record.approved_by.is_some()
                || !constant_time_eq(&supplied_hash, &record.confirmation_hash)
            {
                return Ok(false);
            }
            if Instant::now() >= record.expires_at {
                let component_id = record.approval.component_id.clone();
                pending.remove(id);
                (component_id, Value::Null, true)
            } else {
                record.processing = true;
                (
                    record.approval.component_id.clone(),
                    record.payload.clone(),
                    false,
                )
            }
        };
        if expired {
            self.audit.append(&AuditEvent::new(
                "action_approval_expired",
                Some(component_id),
                "sensitive_action",
                "expired",
                "system",
                Some(id.to_owned()),
                "Approval expired before it was approved",
            )?)?;
            return Ok(false);
        }

        let audit_result = AuditEvent::new(
            "action_approved",
            Some(component_id.clone()),
            "sensitive_action",
            "approved",
            actor,
            Some(id.to_owned()),
            "Operator approved a pending sensitive action",
        )
        .and_then(|event| event.with_payload(&payload))
        .and_then(|event| self.audit.append(&event));
        if let Err(error) = audit_result {
            if let Ok(mut pending) = self.pending.lock()
                && let Some(record) = pending.get_mut(id)
            {
                record.processing = false;
            }
            return Err(error.into());
        }

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ApprovalError::LockPoisoned)?;
        let Some(record) = pending.get_mut(id) else {
            return Ok(false);
        };
        if Instant::now() >= record.expires_at {
            pending.remove(id);
            drop(pending);
            self.audit.append(&AuditEvent::new(
                "action_approval_expired",
                Some(component_id),
                "sensitive_action",
                "expired",
                "system",
                Some(id.to_owned()),
                "Approval expired while the decision was being recorded",
            )?)?;
            return Ok(false);
        }
        if !record.processing || record.approved_by.is_some() {
            return Ok(false);
        }
        record.approved_by = Some(actor.to_owned());
        record.processing = false;
        Ok(true)
    }

    pub(crate) fn deny(&self, id: &str, actor: &str) -> Result<bool, ApprovalError> {
        if actor.trim().is_empty() || actor.len() > 128 {
            return Err(ApprovalError::InvalidRequest(
                "invalid approval actor".into(),
            ));
        }
        let (component_id, payload) = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| ApprovalError::LockPoisoned)?;
            let Some(record) = pending.get_mut(id) else {
                return Ok(false);
            };
            if record.processing
                || record.approved_by.is_some()
                || Instant::now() >= record.expires_at
            {
                return Ok(false);
            }
            record.processing = true;
            (record.approval.component_id.clone(), record.payload.clone())
        };

        let audit_result = AuditEvent::new(
            "action_denied",
            Some(component_id),
            "sensitive_action",
            "denied",
            actor,
            Some(id.to_owned()),
            "Operator denied a pending sensitive action",
        )
        .and_then(|event| event.with_payload(&payload))
        .and_then(|event| self.audit.append(&event));
        if let Err(error) = audit_result {
            if let Ok(mut pending) = self.pending.lock()
                && let Some(record) = pending.get_mut(id)
            {
                record.processing = false;
            }
            return Err(error.into());
        }

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ApprovalError::LockPoisoned)?;
        if pending
            .get(id)
            .is_some_and(|record| record.processing && record.approved_by.is_none())
        {
            pending.remove(id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Consumes an approved action exactly once. Expired or pending requests return None.
    pub(crate) fn take_approved(&self, id: &str) -> Result<Option<ApprovedAction>, ApprovalError> {
        let (approval, component_id, actor, payload) = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| ApprovalError::LockPoisoned)?;
            let Some(record) = pending.get_mut(id) else {
                return Ok(None);
            };
            if record.processing {
                return Ok(None);
            }
            if Instant::now() >= record.expires_at {
                let component_id = record.approval.component_id.clone();
                pending.remove(id);
                drop(pending);
                self.audit.append(&AuditEvent::new(
                    "action_approval_expired",
                    Some(component_id),
                    "sensitive_action",
                    "expired",
                    "system",
                    Some(id.to_owned()),
                    "Approval expired before the action was consumed",
                )?)?;
                return Ok(None);
            }
            let Some(actor) = record.approved_by.clone() else {
                return Ok(None);
            };
            record.processing = true;
            (
                record.approval.clone(),
                record.approval.component_id.clone(),
                actor,
                record.payload.clone(),
            )
        };

        let audit_result = AuditEvent::new(
            "approved_action_consumed",
            Some(component_id),
            "sensitive_action",
            "consumed",
            &actor,
            Some(id.to_owned()),
            "Approved action ticket consumed once by the caller",
        )
        .and_then(|event| event.with_payload(&payload))
        .and_then(|event| self.audit.append(&event));
        if let Err(error) = audit_result {
            if let Ok(mut pending) = self.pending.lock()
                && let Some(record) = pending.get_mut(id)
            {
                record.processing = false;
            }
            return Err(error.into());
        }

        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ApprovalError::LockPoisoned)?;
        let Some(record) = pending.remove(id) else {
            return Ok(None);
        };
        if !record.processing || record.approved_by.as_deref() != Some(actor.as_str()) {
            return Ok(None);
        }
        Ok(Some(ApprovedAction {
            approval,
            approved_by: actor,
            payload: record.payload,
        }))
    }

    #[allow(dead_code)]
    pub(crate) fn list_pending(&self) -> Result<Vec<PendingApproval>, ApprovalError> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| ApprovalError::LockPoisoned)?;
        let now = Instant::now();
        pending.retain(|_, record| now < record.expires_at);
        Ok(pending
            .values()
            .filter(|record| {
                !record.processing && record.approved_by.is_none() && now < record.expires_at
            })
            .map(|record| record.approval.clone())
            .collect())
    }
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn approval_code_notice_is_suppressed_without_an_interactive_terminal() {
        assert!(terminal_approval_notice(false, "ap-test", "demo-tool", "secret-code").is_none());
    }

    #[test]
    fn approval_code_notice_is_available_for_an_interactive_terminal() {
        let notice = terminal_approval_notice(true, "ap-test", "demo-tool", "secret-code")
            .expect("interactive terminal should receive the approval notice");
        assert!(notice.contains("Approval: ap-test"));
        assert!(notice.contains("Component: demo-tool"));
        assert!(notice.contains("Confirmation code: secret-code"));
    }

    fn audit_log() -> (AuditLog, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "qwark-approval-{}-{}.jsonl",
            std::process::id(),
            NEXT_PATH.fetch_add(1, Ordering::Relaxed)
        ));
        (AuditLog::open(&path).unwrap(), path)
    }

    #[test]
    fn action_requires_approval_and_is_consumed_once() {
        let (audit, path) = audit_log();
        let queue = ApprovalQueue::new(audit);
        let request = queue
            .request(
                "demo-tool",
                Permission::FilesystemWrite,
                "Write a generated report",
                serde_json::json!({"path":"report.txt","content":"example"}),
                60_000,
            )
            .unwrap();

        assert!(queue.take_approved(&request.id).unwrap().is_none());
        assert!(
            !queue
                .approve(&request.id, "local_user", "incorrect-code")
                .unwrap()
        );
        assert!(
            queue
                .approve(
                    &request.id,
                    "local_user",
                    &queue.confirmation_code_for_test(&request.id).unwrap()
                )
                .unwrap()
        );
        let approved = queue.take_approved(&request.id).unwrap().unwrap();
        assert_eq!(approved.payload["path"], "report.txt");
        assert!(queue.take_approved(&request.id).unwrap().is_none());
        let events = fs::read_to_string(&path).unwrap();
        assert_eq!(events.lines().count(), 3);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn denied_action_cannot_be_consumed() {
        let (audit, path) = audit_log();
        let queue = ApprovalQueue::new(audit);
        let request = queue
            .request(
                "demo-tool",
                Permission::Network,
                "Call an external endpoint",
                serde_json::json!({"url":"https://example.invalid"}),
                60_000,
            )
            .unwrap();
        assert!(queue.deny(&request.id, "local_user").unwrap());
        assert!(queue.take_approved(&request.id).unwrap().is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn enforces_per_component_pending_request_limit() {
        let (audit, path) = audit_log();
        let queue = ApprovalQueue::new(audit);
        for index in 0..MAX_PENDING_PER_COMPONENT {
            queue
                .request(
                    "demo-tool",
                    Permission::Network,
                    &format!("Request {index}"),
                    serde_json::json!({"index": index}),
                    60_000,
                )
                .unwrap();
        }
        assert!(matches!(
            queue.request(
                "demo-tool",
                Permission::Network,
                "One too many",
                serde_json::Value::Null,
                60_000,
            ),
            Err(ApprovalError::InvalidRequest(_))
        ));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rejects_unbounded_expiry_and_empty_summaries() {
        let (audit, path) = audit_log();
        let queue = ApprovalQueue::new(audit);
        assert!(
            queue
                .request(
                    "demo-tool",
                    Permission::Network,
                    "",
                    serde_json::Value::Null,
                    60_000,
                )
                .is_err()
        );
        assert!(
            queue
                .request(
                    "demo-tool",
                    Permission::Network,
                    "Long-lived approval",
                    serde_json::Value::Null,
                    MAX_APPROVAL_TTL_MS + 1,
                )
                .is_err()
        );
        let _ = fs::remove_file(path);
    }
}
