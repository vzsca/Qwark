use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    file_security::{configure_no_follow, validate_regular_file},
    manifest::valid_id,
};

#[cfg(not(test))]
const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(test)]
const MAX_SEGMENT_BYTES: u64 = 64 * 1024;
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditEvent {
    #[serde(default)]
    pub sequence: u64,
    pub timestamp_unix_ms: u128,
    pub event_type: String,
    pub component_id: Option<String>,
    pub action: String,
    pub decision: String,
    pub actor: String,
    pub correlation_id: Option<String>,
    /// A short, non-sensitive description. Never put secrets or raw tool arguments here.
    pub summary: String,
    #[serde(default)]
    pub payload_sha256: Option<String>,
    #[serde(default)]
    pub previous_hash: String,
    #[serde(default)]
    pub hash: String,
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
            sequence: 0,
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
            payload_sha256: None,
            previous_hash: String::new(),
            hash: String::new(),
        };
        event.validate()?;
        Ok(event)
    }

    /// Attaches a digest of the exact approved payload without storing its raw contents.
    pub fn with_payload(self, payload: &serde_json::Value) -> Result<Self, AuditError> {
        let bytes = serde_json::to_vec(payload)?;
        let mut event = self;
        event.payload_sha256 = Some(hash_hex(&bytes));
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
            || self
                .payload_sha256
                .as_ref()
                .is_some_and(|hash| !is_hash(hash))
            || (!self.previous_hash.is_empty() && !is_hash(&self.previous_hash))
            || (!self.hash.is_empty() && !is_hash(&self.hash))
        {
            return Err(AuditError::InvalidEvent(
                "field is empty, too long, or contains an invalid component ID or hash".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    /// Opens an append-only JSONL audit log. The parent directory must already exist.
    /// Segments rotate automatically at 64 MiB while preserving one hash chain.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, AuditError> {
        let path = resolve_file_path(path.into())?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => Self::validate_metadata(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path.parent().unwrap_or_else(|| Path::new("."));
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                configure_no_follow(&mut options);
                let created = options.open(&path)?;
                validate_regular_file(&created)?;
                if let Ok(directory) = File::open(parent) {
                    let _ = directory.sync_all();
                }
            }
            Err(error) => return Err(error.into()),
        }
        let log = Self { path };
        log.verify_chain()?;
        Ok(log)
    }

    fn validate_metadata(metadata: &fs::Metadata) -> Result<(), AuditError> {
        if !metadata.is_file() {
            return Err(AuditError::InvalidLog(
                "log path must be a regular file, not a symlink".into(),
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
        Ok(())
    }

    fn acquire_file_lock(&self) -> Result<File, AuditError> {
        let lock_path = self.path.with_extension("lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        configure_no_follow(&mut options);
        let file = options.open(lock_path)?;
        let metadata = validate_regular_file(&file)?;
        // Lock files are security-sensitive coordination objects too: do not
        // accept a pre-created group/world-accessible empty file.
        Self::validate_metadata(&metadata)?;
        file.lock()?;
        Ok(file)
    }

    pub fn append(&self, event: &AuditEvent) -> Result<(), AuditError> {
        event.validate()?;
        let _file_lock = self.acquire_file_lock()?;

        let metadata = fs::symlink_metadata(&self.path)?;
        Self::validate_metadata(&metadata)?;
        let mut previous_sequence = 0_u64;
        let mut previous_hash = String::new();
        let mut last_path = if metadata.len() > 0 {
            Some(self.path.clone())
        } else {
            self.segment_paths()?.pop()
        };
        if let Some(last_path) = last_path.take() {
            let mut reader = open_no_follow_read(&last_path)?;
            let length = reader.metadata()?.len();
            let tail_start = length.saturating_sub((MAX_EVENT_BYTES + 1) as u64);
            reader.seek(SeekFrom::Start(tail_start))?;
            let mut tail = String::with_capacity((length - tail_start) as usize);
            reader.read_to_string(&mut tail)?;
            if !tail.ends_with('\n') {
                return Err(AuditError::InvalidLog(
                    "audit segment ends with an incomplete JSONL record".into(),
                ));
            }
            let last_line = tail.lines().last().ok_or_else(|| {
                AuditError::InvalidLog("audit segment contains no complete JSONL record".into())
            })?;
            let previous: AuditEvent = serde_json::from_str(last_line).map_err(|error| {
                AuditError::InvalidLog(format!("last audit record is invalid: {error}"))
            })?;
            previous.validate()?;
            previous_sequence = previous.sequence;
            previous_hash = previous.hash;
        }

        let mut chained = event.clone();
        chained.sequence = previous_sequence
            .checked_add(1)
            .ok_or_else(|| AuditError::InvalidLog("audit sequence overflow".into()))?;
        chained.previous_hash = previous_hash;
        chained.hash.clear();
        let canonical = serde_json::to_vec(&chained)?;
        chained.hash = hash_hex(&canonical);
        let mut bytes = serde_json::to_vec(&chained)?;
        if bytes.len() + 1 > MAX_EVENT_BYTES {
            return Err(AuditError::InvalidEvent(
                "serialized event exceeds 16 KiB".into(),
            ));
        }
        bytes.push(b'\n');
        if metadata.len() > 0
            && metadata.len().saturating_add(bytes.len() as u64) > MAX_SEGMENT_BYTES
        {
            let segment = self.path.with_file_name(format!(
                "{}.segment-{previous_sequence:020}",
                self.path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("audit.jsonl")
            ));
            if segment.exists() {
                return Err(AuditError::InvalidLog(
                    "audit segment already exists; refusing to overwrite it".into(),
                ));
            }
            fs::rename(&self.path, &segment)?;
            let mut create = OpenOptions::new();
            create.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                create.mode(0o600);
            }
            configure_no_follow(&mut create);
            let fresh = create.open(&self.path)?;
            validate_regular_file(&fresh)?;
            fresh.sync_all()?;
        }

        let mut options = OpenOptions::new();
        options.append(true);
        configure_no_follow(&mut options);
        let mut file = options.open(&self.path)?;
        let opened_metadata = validate_regular_file(&file)?;
        let original_len = opened_metadata.len();
        if let Err(error) = file.write_all(&bytes) {
            let _ = file.set_len(original_len);
            let _ = file.sync_all();
            return Err(error.into());
        }
        file.sync_data()?;
        Ok(())
    }

    /// Verifies every archived segment and the active file as one continuous
    /// hash chain. Records are streamed to keep memory use independent of log size.
    pub fn verify_chain(&self) -> Result<(), AuditError> {
        let _file_lock = self.acquire_file_lock()?;
        let mut paths = self.segment_paths()?;
        paths.push(self.path.clone());
        let mut expected = (0_u64, String::new());
        for path in paths {
            let file = open_no_follow_read(&path)?;
            let mut reader = BufReader::new(file);
            expected = verify_reader(&mut reader, expected)?;
        }
        Ok(())
    }

    fn segment_paths(&self) -> Result<Vec<PathBuf>, AuditError> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let filename = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| AuditError::InvalidLog("audit path has no UTF-8 filename".into()))?;
        let prefix = format!("{filename}.segment-");
        let mut paths = Vec::new();
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let metadata = fs::symlink_metadata(entry.path())?;
                Self::validate_metadata(&metadata)?;
                paths.push(entry.path());
            }
        }
        paths.sort();
        Ok(paths)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn open_no_follow_read(path: &Path) -> Result<File, AuditError> {
    let mut options = OpenOptions::new();
    options.read(true);
    configure_no_follow(&mut options);
    let file = options.open(path)?;
    validate_regular_file(&file)?;
    Ok(file)
}

fn resolve_file_path(path: PathBuf) -> Result<PathBuf, AuditError> {
    let file_name = path
        .file_name()
        .ok_or_else(|| AuditError::InvalidLog("audit path must name a file".into()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(parent.canonicalize()?.join(file_name))
}

fn verify_contents(contents: &str) -> Result<(u64, String), AuditError> {
    if !contents.is_empty() && !contents.ends_with('\n') {
        return Err(AuditError::InvalidLog(
            "audit log ends with an incomplete JSONL record".into(),
        ));
    }
    let mut reader = BufReader::new(contents.as_bytes());
    verify_reader(&mut reader, (0, String::new()))
}

fn verify_reader<R: BufRead>(
    reader: &mut R,
    mut chain: (u64, String),
) -> Result<(u64, String), AuditError> {
    let mut expected_sequence = chain.0.saturating_add(1);
    let mut expected_previous = chain.1.clone();
    let mut chain_started = chain.0 > 0;
    let mut line = String::new();
    let mut line_number = 0_usize;
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            break;
        }
        line_number += 1;
        if !line.ends_with('\n') {
            return Err(AuditError::InvalidLog(
                "audit log ends with an incomplete JSONL record".into(),
            ));
        }
        let record_text = line.trim_end_matches('\n');
        if record_text.is_empty() {
            return Err(AuditError::InvalidLog(format!(
                "empty audit record at line {line_number}"
            )));
        }
        let mut record: AuditEvent = serde_json::from_str(record_text).map_err(|error| {
            AuditError::InvalidLog(format!("invalid record at line {line_number}: {error}"))
        })?;
        record.validate()?;
        if record.sequence == 0 && record.hash.is_empty() {
            if chain_started {
                return Err(AuditError::InvalidLog(format!(
                    "unchained record after hash chain start at line {line_number}"
                )));
            }
            continue;
        }
        chain_started = true;
        if record.sequence != expected_sequence
            || record.previous_hash != expected_previous
            || !is_hash(&record.hash)
        {
            return Err(AuditError::InvalidLog(format!(
                "hash-chain sequence mismatch at line {line_number}"
            )));
        }
        let claimed_hash = record.hash.clone();
        record.hash.clear();
        let canonical = serde_json::to_vec(&record)?;
        if hash_hex(&canonical) != claimed_hash {
            return Err(AuditError::InvalidLog(format!(
                "hash-chain integrity failure at line {line_number}"
            )));
        }
        chain = (record.sequence, claimed_hash.clone());
        expected_previous = claimed_hash;
        expected_sequence = expected_sequence
            .checked_add(1)
            .ok_or_else(|| AuditError::InvalidLog("audit sequence overflow".into()))?;
    }
    Ok(chain)
}

fn hash_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(64);
    for &byte in Sha256::digest(bytes).iter() {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn is_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn test_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "qwark-audit-{}-{}.jsonl",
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
        log.verify_chain().unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        for (index, line) in contents.lines().enumerate() {
            let parsed: AuditEvent = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.component_id.as_deref(), Some("demo-tool"));
            assert_eq!(parsed.sequence, index as u64 + 1);
            assert!(is_hash(&parsed.hash));
        }
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rotates_segments_and_keeps_one_continuous_chain() {
        let path = test_path();
        let log = AuditLog::open(&path).unwrap();
        for index in 0..48 {
            let event = AuditEvent::new(
                "test_rotation",
                Some("demo-tool".into()),
                "append",
                "recorded",
                "test",
                Some(format!("rotation-{index}")),
                "x".repeat(1_500),
            )
            .unwrap();
            log.append(&event).unwrap();
        }
        let segments = log.segment_paths().unwrap();
        assert!(!segments.is_empty());
        log.verify_chain().unwrap();
        drop(log);
        let reopened = AuditLog::open(&path).unwrap();
        reopened.append(&event()).unwrap();
        reopened.verify_chain().unwrap();
        for segment in reopened.segment_paths().unwrap() {
            let _ = fs::remove_file(segment);
        }
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn detects_modified_audit_records() {
        let path = test_path();
        let log = AuditLog::open(&path).unwrap();
        log.append(&event()).unwrap();
        let mut contents = fs::read_to_string(&path).unwrap();
        contents = contents.replace("Approved a bounded file operation", "Altered audit entry");
        fs::write(&path, contents).unwrap();
        assert!(matches!(log.verify_chain(), Err(AuditError::InvalidLog(_))));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rejects_symlink_log_paths() {
        let target = test_path();
        fs::write(&target, "").unwrap();
        #[cfg(unix)]
        {
            let path = test_path();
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
                "Rejected"
            )
            .is_err()
        );
    }
}
