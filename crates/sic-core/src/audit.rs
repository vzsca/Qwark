use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::manifest::valid_id;

const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum AuditError {
    #[error("audit log I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("audit event serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("audit log is invalid: {0}")]
    InvalidLog(String),
    #[error("audit event is invalid: {0}")]
    InvalidEvent(String),
    #[error("audit log lock is poisoned")]
    LockPoisoned,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditEvent {
    pub timestamp_unix_ms: u128,
    pub event_type: String,
    pub component_id: Option<String>,
    pub action: String,
    pub decision: String,
    pub actor: String,
    pub correlation_id: Option<String>,
    /// A short, non-sensitive description. Never put secrets or raw tool arguments here.
    pub summary: String,
}

impl AuditEvent {
    pub fn new(
        event_type: impl Into<String>,
        component_id: Option<String>,
        action: impl Into<String>,
        decision: impl Into<String>,
        actor: impl Into<String>,
        correlation_id: Option<String>,
        summary: impl Into<String>,
    ) -> Result<Self, AuditError> {
        let event = Self {
            timestamp_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            event_type: event_type.into(),
            component_id,
            action: action.into(),
            decision: decision.into(),
            actor: actor.into(),
            correlation_id,
            summary: summary.into(),
        };
        event.validate()?;
        Ok(event)
    }

    fn validate(&self) -> Result<(), AuditError> {
        if self.event_type.is_empty()
            || self.event_type.len() > 64
            || self.action.is_empty()
            || self.action.len() > 128
            || self.decision.is_empty()
            || self.decision.len() > 32
            || self.actor.is_empty()
            || self.actor.len() > 128
            || self.summary.len() > 2_000
            || self
                .correlation_id
                .as_ref()
                .is_some_and(|value| value.len() > 128)
            || self.component_id.as_ref().is_some_and(|id| !valid_id(id))
        {
            return Err(AuditError::InvalidEvent(
                "field is empty, too long, or contains an invalid component ID".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AuditLog {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl AuditLog {
    /// Opens an append-only JSONL audit log. The parent directory must already exist.
    /// The file is capped at 64 MiB; this implementation intentionally does not rotate
    /// or truncate logs because doing so would silently discard audit history.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, AuditError> {
        let path = path.into();
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(AuditError::InvalidLog(
                        "log path must be a regular file, not a symlink".into(),
                    ));
                }
                if metadata.len() > MAX_LOG_BYTES {
                    return Err(AuditError::InvalidLog(
                        "log exceeds the 64 MiB limit".into(),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if metadata.permissions().mode() & 0o077 != 0 {
                        return Err(AuditError::InvalidLog(
                            "log permissions are too broad; expected owner-only access".into(),
                        ));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().unwrap_or_else(|| Path::new("."));
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                options.open(&path)?;
                if let Ok(directory) = File::open(parent) {
                    let _ = directory.sync_all();
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(Self {
            path,
            lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn append(&self, event: &AuditEvent) -> Result<(), AuditError> {
        event.validate()?;
        let _guard = self.lock.lock().map_err(|_| AuditError::LockPoisoned)?;
        let mut bytes = serde_json::to_vec(event)?;
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(AuditError::InvalidEvent(
                "serialized event exceeds 16 KiB".into(),
            ));
        }
        bytes.push(b'\n');

        let metadata = fs::symlink_metadata(&self.path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(AuditError::InvalidLog(
                "log path changed to a non-regular file".into(),
            ));
        }
        if metadata.len().saturating_add(bytes.len() as u64) > MAX_LOG_BYTES {
            return Err(AuditError::InvalidLog(
                "log reached its 64 MiB limit; archive it explicitly before continuing".into(),
            ));
        }

        let mut options = OpenOptions::new();
        options.append(true);
        let mut file = options.open(&self.path)?;
        file.write_all(&bytes)?;
        file.sync_data()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn test_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "sic-audit-{}-{}.jsonl",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn event() -> AuditEvent {
        AuditEvent::new(
            "action_approval",
            Some("demo-tool".into()),
            "filesystem_write",
            "approved",
            "local_user",
            Some("task-42".into()),
            "Approved a bounded file operation",
        )
        .unwrap()
    }

    #[test]
    fn appends_valid_json_lines_and_preserves_existing_entries() {
        let path = test_path();
        let log = AuditLog::open(&path).unwrap();
        log.append(&event()).unwrap();
        log.append(&event()).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        for line in contents.lines() {
            let parsed: AuditEvent = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.component_id.as_deref(), Some("demo-tool"));
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rejects_symlink_log_paths() {
        let path = test_path();
        let target = test_path();
        fs::write(&target, "").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(matches!(
                AuditLog::open(&path),
                Err(AuditError::InvalidLog(_))
            ));
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(target);
        }
        #[cfg(not(unix))]
        {
            let _ = fs::remove_file(target);
        }
    }

    #[test]
    fn rejects_invalid_component_ids() {
        assert!(
            AuditEvent::new(
                "permission",
                Some("../bad".into()),
                "network",
                "denied",
                "local_user",
                None,
                "Rejected",
            )
            .is_err()
        );
    }
}
