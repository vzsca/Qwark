use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    data_lock::{AppDataLock, AppDataLockError},
    file_security::{configure_no_follow, validate_regular_file},
    process_lock::{AppProcessLock, ProcessLockError},
    storage::{AppPaths, AppStorage, ModelRecord, StorageError},
};

const MAX_MODEL_BYTES: u64 = 512 * 1024 * 1024 * 1024;
const COPY_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum ModelManagerError {
    #[error("model filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("model catalogue operation failed: {0}")]
    Storage(#[from] StorageError),
    #[error("invalid model: {0}")]
    InvalidInput(&'static str),
    #[error("model '{0}' was not found")]
    NotFound(String),
    #[error(transparent)]
    DataLock(#[from] AppDataLockError),
    #[error(transparent)]
    ProcessLock(#[from] ProcessLockError),
    #[error("model removal could not restore its original file; recovery file remains at {0}")]
    RecoveryFailed(String),
}

#[derive(Clone)]
pub struct ModelManager {
    paths: AppPaths,
    storage: AppStorage,
}

impl ModelManager {
    pub fn new(paths: AppPaths, storage: AppStorage) -> Self {
        Self { paths, storage }
    }

    /// Import a local GGUF file into the private managed model directory.
    /// The source is opened without following symlinks, copied to a new
    /// create-new destination, hashed while copying, and catalogued only
    /// after the copy has been flushed successfully.
    pub fn import_gguf(
        &self,
        source: &Path,
        display_name: &str,
        license: Option<&str>,
    ) -> Result<ModelRecord, ModelManagerError> {
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let name = display_name.trim();
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return Err(ModelManagerError::InvalidInput(
                "model name must be 1-256 printable bytes",
            ));
        }
        if !source
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
        {
            return Err(ModelManagerError::InvalidInput(
                "only .gguf files are supported",
            ));
        }
        if let Some(value) = license
            && (value.len() > 256 || value.chars().any(char::is_control))
        {
            return Err(ModelManagerError::InvalidInput(
                "license must be at most 256 printable bytes",
            ));
        }

        let mut source_options = OpenOptions::new();
        source_options.read(true);
        configure_no_follow(&mut source_options);
        let mut input = source_options.open(source)?;
        let metadata = validate_regular_file(&input)?;
        let expected_size = metadata.len();
        if expected_size < 24 {
            return Err(ModelManagerError::InvalidInput(
                "file is too small to contain a GGUF header",
            ));
        }
        let mut header = [0_u8; 8];
        input.read_exact(&mut header)?;
        let version = u32::from_le_bytes(header[4..8].try_into().expect("fixed-size GGUF header"));
        if &header[..4] != b"GGUF" || !matches!(version, 2 | 3) {
            return Err(ModelManagerError::InvalidInput(
                "file does not have a supported GGUF v2/v3 header",
            ));
        }
        input.seek(SeekFrom::Start(0))?;
        if expected_size == 0 || expected_size > MAX_MODEL_BYTES {
            return Err(ModelManagerError::InvalidInput(
                "GGUF file is empty or exceeds the 512 GiB import limit",
            ));
        }

        let id = Uuid::new_v4().to_string();
        let filename = format!("{id}.gguf");
        let destination = self.paths.models.join(&filename);
        let available = fs2::available_space(&self.paths.models)?;
        if available < expected_size {
            return Err(ModelManagerError::Io(io::Error::new(
                io::ErrorKind::StorageFull,
                format!(
                    "insufficient free space: need {expected_size} bytes, have {available} bytes"
                ),
            )));
        }

        let mut output_options = OpenOptions::new();
        output_options.write(true).create_new(true);
        configure_no_follow(&mut output_options);
        let mut output = output_options.open(&destination)?;

        let copy_result = copy_and_hash(&mut input, &mut output, expected_size);
        let (size_bytes, sha256) = match copy_result {
            Ok(result) => result,
            Err(error) => {
                drop(output);
                let _ = fs::remove_file(&destination);
                return Err(error.into());
            }
        };
        if let Err(error) = output.sync_all() {
            drop(output);
            let _ = fs::remove_file(&destination);
            return Err(error.into());
        }
        drop(output);

        let record = ModelRecord {
            id: id.clone(),
            name: name.to_owned(),
            format: "gguf".into(),
            relative_path: filename,
            size_bytes,
            sha256: Some(sha256),
            license: license
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            created_at: String::new(),
        };
        if let Err(error) = self.storage.upsert_model(&record) {
            let _ = fs::remove_file(&destination);
            return Err(error.into());
        }
        self.storage
            .list_models()?
            .into_iter()
            .find(|model| model.id == id)
            .ok_or(ModelManagerError::InvalidInput(
                "imported model was not found in the catalogue",
            ))
    }

    /// Allocate a unique staging path inside the managed model directory.
    /// Uploading here avoids a second full-size copy when the import is committed.
    pub fn staging_path(&self) -> Result<PathBuf, ModelManagerError> {
        let root = self.model_mount_path()?;
        Ok(root.join(format!(".upload-{}.tmp", Uuid::new_v4())))
    }

    /// Remove abandoned upload files left by an interrupted Core process.
    /// This runs during startup, before the API accepts new uploads.
    pub fn cleanup_staged_uploads(&self) -> Result<usize, ModelManagerError> {
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let root = self.model_mount_path()?;
        let mut removed = 0;
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let path = entry.path();
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            if !filename.starts_with(".upload-") || !filename.ends_with(".tmp") {
                continue;
            }

            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                continue;
            }
            let mut options = OpenOptions::new();
            options.read(true);
            configure_no_follow(&mut options);
            let file = options.open(&path)?;
            validate_regular_file(&file)?;
            drop(file);
            fs::remove_file(path)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Validate and atomically adopt an uploaded staging file. The staging
    /// file must be a direct child of the private model directory.
    pub fn import_staged_gguf(
        &self,
        staged: &Path,
        display_name: &str,
        license: Option<&str>,
    ) -> Result<ModelRecord, ModelManagerError> {
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let name = display_name.trim();
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return Err(ModelManagerError::InvalidInput(
                "model name must be 1-256 printable bytes",
            ));
        }
        if let Some(value) = license
            && (value.len() > 256 || value.chars().any(char::is_control))
        {
            return Err(ModelManagerError::InvalidInput(
                "license must be at most 256 printable bytes",
            ));
        }

        let root = self.model_mount_path()?;
        if staged.parent() != Some(root.as_path()) {
            return Err(ModelManagerError::InvalidInput(
                "staged upload must be inside the managed model directory",
            ));
        }
        let filename = staged
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if !filename.starts_with(".upload-") || !filename.ends_with(".tmp") {
            return Err(ModelManagerError::InvalidInput(
                "staged upload has an invalid filename",
            ));
        }

        let mut options = OpenOptions::new();
        options.read(true).write(true);
        configure_no_follow(&mut options);
        let mut input = options.open(staged)?;
        let metadata = validate_regular_file(&input)?;
        let expected_size = metadata.len();
        if !(24..=MAX_MODEL_BYTES).contains(&expected_size) {
            return Err(ModelManagerError::InvalidInput(
                "staged GGUF has an invalid size",
            ));
        }
        let mut header = [0_u8; 8];
        input.read_exact(&mut header)?;
        let version = u32::from_le_bytes(header[4..8].try_into().expect("fixed-size GGUF header"));
        if &header[..4] != b"GGUF" || !matches!(version, 2 | 3) {
            return Err(ModelManagerError::InvalidInput(
                "file does not have a supported GGUF v2/v3 header",
            ));
        }
        input.seek(SeekFrom::Start(0))?;

        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
        let mut hashed = 0_u64;
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hashed = hashed
                .checked_add(read as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "model size overflow"))?;
            if hashed > expected_size || hashed > MAX_MODEL_BYTES {
                return Err(ModelManagerError::InvalidInput(
                    "staged upload changed or exceeds the model size limit",
                ));
            }
            hasher.update(&buffer[..read]);
        }
        if hashed != expected_size {
            return Err(ModelManagerError::InvalidInput(
                "staged upload size changed during validation",
            ));
        }
        input.sync_all()?;
        drop(input);

        let id = Uuid::new_v4().to_string();
        let final_name = format!("{id}.gguf");
        let destination = root.join(&final_name);
        fs::rename(staged, &destination)?;
        let record = ModelRecord {
            id: id.clone(),
            name: name.to_owned(),
            format: "gguf".into(),
            relative_path: final_name,
            size_bytes: hashed,
            sha256: Some(format!("{:x}", hasher.finalize())),
            license: license
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            created_at: String::new(),
        };
        if let Err(error) = self.storage.upsert_model(&record) {
            let _ = fs::remove_file(&destination);
            return Err(error.into());
        }
        self.storage
            .list_models()?
            .into_iter()
            .find(|model| model.id == id)
            .ok_or(ModelManagerError::InvalidInput(
                "imported model was not found in the catalogue",
            ))
    }

    /// Remove a model only when its catalogue path is the expected managed
    /// filename and the opened object is a regular non-reparse file.
    pub fn remove(&self, id: &str) -> Result<(), ModelManagerError> {
        // A running Core may have a container with this model bind-mounted.
        // Require the Core to be stopped before removing the backing file.
        let _process_lock = AppProcessLock::acquire(&self.paths.root)?;
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let model = self
            .storage
            .list_models()?
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| ModelManagerError::NotFound(id.to_owned()))?;
        if model.format != "gguf"
            || model.relative_path != format!("{id}.gguf")
            || Uuid::parse_str(&model.id).is_err()
        {
            return Err(ModelManagerError::InvalidInput(
                "catalogue path is not a managed GGUF filename",
            ));
        }
        let root = fs::canonicalize(&self.paths.models)?;
        let path = root.join(&model.relative_path);
        let mut options = OpenOptions::new();
        options.read(true);
        configure_no_follow(&mut options);
        let mut file = options.open(&path)?;
        let metadata = validate_regular_file(&file)?;
        if metadata.len() != model.size_bytes {
            return Err(ModelManagerError::InvalidInput(
                "model file size no longer matches its catalogue record",
            ));
        }
        let expected_hash = model
            .sha256
            .as_deref()
            .ok_or(ModelManagerError::InvalidInput(
                "model catalogue record has no SHA-256 digest",
            ))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual_hash = format!("{:x}", hasher.finalize());
        if actual_hash != expected_hash {
            return Err(ModelManagerError::InvalidInput(
                "model file SHA-256 no longer matches its catalogue record",
            ));
        }
        let canonical = fs::canonicalize(&path)?;
        if canonical.parent() != Some(root.as_path()) {
            return Err(ModelManagerError::InvalidInput(
                "model file escaped the managed directory",
            ));
        }
        drop(file);

        // Rename first so the catalogue never points at a partially removed
        // file. The recovery marker lets startup finish or roll back a crash
        // between the filesystem rename and the SQLite delete.
        let quarantine = root.join(format!(".delete-{id}-{}.tmp", Uuid::new_v4()));
        fs::rename(&path, &quarantine)?;
        match self.storage.delete_model(id) {
            Ok(true) => {
                if let Err(error) = fs::remove_file(&quarantine) {
                    tracing::warn!(
                        model_id = %id,
                        recovery_file = %quarantine.display(),
                        %error,
                        "Model was removed from the catalogue; deferred deletion cleanup to startup"
                    );
                }
                Ok(())
            }
            Ok(false) => {
                fs::rename(&quarantine, &path).map_err(|_| {
                    ModelManagerError::RecoveryFailed(quarantine.display().to_string())
                })?;
                Err(ModelManagerError::NotFound(id.to_owned()))
            }
            Err(error) => {
                fs::rename(&quarantine, &path).map_err(|_| {
                    ModelManagerError::RecoveryFailed(quarantine.display().to_string())
                })?;
                Err(error.into())
            }
        }
    }

    /// Recover interrupted model removals. A catalogue entry means the
    /// original file must be restored; no catalogue entry means deletion
    /// completed and the quarantined bytes can be discarded.
    pub fn cleanup_stale_deletions(&self) -> Result<usize, ModelManagerError> {
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let root = self.model_mount_path()?;
        let catalogued = self.storage.list_models()?;
        let mut recovered = 0;

        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(filename) = filename.to_str() else {
                continue;
            };
            let Some(body) = filename
                .strip_prefix(".delete-")
                .and_then(|value| value.strip_suffix(".tmp"))
            else {
                continue;
            };
            if body.len() != 73 || body.as_bytes()[36] != b'-' {
                continue;
            }
            let model_id = &body[..36];
            let operation_id = &body[37..];
            if Uuid::parse_str(model_id).is_err() || Uuid::parse_str(operation_id).is_err() {
                continue;
            }

            let path = entry.path();
            let file_type = entry.file_type()?;
            if !file_type.is_file() || file_type.is_symlink() {
                continue;
            }

            let original = root.join(format!("{model_id}.gguf"));
            if let Some(model) = catalogued.iter().find(|model| model.id == model_id) {
                let restore_quarantine = match fs::symlink_metadata(&original) {
                    Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                        false
                    }
                    Ok(_) => {
                        return Err(ModelManagerError::InvalidInput(
                            "cannot recover model removal because the original path is not a regular file",
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => true,
                    Err(error) => return Err(error.into()),
                };
                let candidate = if restore_quarantine { &path } else { &original };
                let mut options = OpenOptions::new();
                options.read(true);
                configure_no_follow(&mut options);
                let mut file = options.open(candidate)?;
                let metadata = validate_regular_file(&file)?;
                if metadata.len() != model.size_bytes {
                    return Err(ModelManagerError::InvalidInput(
                        "model removal recovery file size does not match its catalogue record",
                    ));
                }
                let expected_hash =
                    model
                        .sha256
                        .as_deref()
                        .ok_or(ModelManagerError::InvalidInput(
                            "model catalogue record has no SHA-256 digest",
                        ))?;
                let mut hasher = Sha256::new();
                let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                if format!("{:x}", hasher.finalize()) != expected_hash {
                    return Err(ModelManagerError::InvalidInput(
                        "model removal recovery file SHA-256 does not match its catalogue record",
                    ));
                }
                drop(file);

                if restore_quarantine {
                    fs::rename(&path, &original)?;
                    recovered += 1;
                } else {
                    fs::remove_file(&path)?;
                }
            } else {
                fs::remove_file(&path)?;
                recovered += 1;
            }
        }
        Ok(recovered)
    }

    /// Resolve the Core-owned model directory for a future read-only
    /// inference bind mount. Revalidate it at use time rather than trusting
    /// the path captured during application startup.
    ///
    /// This returns only the managed directory, never a caller-provided path.
    /// The Docker integration must still pass this through its typed workload
    /// profile and must never expose the directory as writable.
    pub fn model_mount_path(&self) -> Result<PathBuf, ModelManagerError> {
        let metadata = fs::symlink_metadata(&self.paths.models)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(ModelManagerError::InvalidInput(
                "managed model directory must be a real directory, not a symlink",
            ));
        }

        let root = fs::canonicalize(&self.paths.root)?;
        let models = fs::canonicalize(&self.paths.models)?;
        if models.parent() != Some(root.as_path()) {
            return Err(ModelManagerError::InvalidInput(
                "managed model directory escaped the application data root",
            ));
        }
        Ok(models)
    }

    /// Resolve one catalogue model to its canonical Core-owned GGUF file.
    /// This is the preferred source for a model-specific, read-only inference
    /// mount; callers never supply a filesystem path.
    pub fn model_file_path(&self, id: &str) -> Result<PathBuf, ModelManagerError> {
        let model = self
            .storage
            .list_models()?
            .into_iter()
            .find(|model| model.id == id)
            .ok_or_else(|| ModelManagerError::NotFound(id.to_owned()))?;

        if model.format != "gguf" || model.relative_path != format!("{id}.gguf") {
            return Err(ModelManagerError::InvalidInput(
                "catalogue path is not a managed GGUF filename",
            ));
        }

        let root = self.model_mount_path()?;
        let path = root.join(&model.relative_path);
        let mut options = OpenOptions::new();
        options.read(true);
        configure_no_follow(&mut options);
        let file = options.open(&path)?;
        validate_regular_file(&file)?;
        let canonical = fs::canonicalize(&path)?;
        if canonical.parent() != Some(root.as_path()) {
            return Err(ModelManagerError::InvalidInput(
                "model file escaped the managed directory",
            ));
        }
        Ok(canonical)
    }

    pub fn list(&self) -> Result<Vec<ModelRecord>, ModelManagerError> {
        Ok(self.storage.list_models()?)
    }
}

fn copy_and_hash(
    input: &mut File,
    output: &mut File,
    expected_size: u64,
) -> io::Result<(u64, String)> {
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
    let mut hasher = Sha256::new();
    let mut copied = 0_u64;
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "model size overflow"))?;
        if copied > expected_size || copied > MAX_MODEL_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "source changed or exceeds the import limit",
            ));
        }
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    if copied != expected_size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "source size changed during import",
        ));
    }
    let digest = format!("{:x}", hasher.finalize());
    Ok((copied, digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!(
            "qwark-model-manager-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn imports_lists_and_removes_a_gguf_file() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fixture.extend_from_slice(b"fixture");
        fs::write(&source, fixture).unwrap();

        let imported = manager
            .import_gguf(&source, "Tiny model", Some("test"))
            .unwrap();
        assert_eq!(imported.format, "gguf");
        assert_eq!(imported.size_bytes, 31);
        assert_eq!(manager.list().unwrap().len(), 1);
        assert!(paths.models.join(&imported.relative_path).is_file());

        manager.remove(&imported.id).unwrap();
        assert!(manager.list().unwrap().is_empty());
        assert!(!paths.models.join(&imported.relative_path).exists());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removes_abandoned_staging_files_without_touching_models() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let abandoned = paths.models.join(".upload-interrupted.tmp");
        let unrelated = paths.models.join("notes.txt");
        fs::write(&abandoned, b"partial upload").unwrap();
        fs::write(&unrelated, b"keep").unwrap();

        assert_eq!(manager.cleanup_staged_uploads().unwrap(), 1);
        assert!(!abandoned.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_staged_gguf_by_atomic_rename_without_a_second_copy() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let staged = manager.staging_path().unwrap();
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fixture.extend_from_slice(b"staged-fixture");
        fs::write(&staged, &fixture).unwrap();

        let imported = manager
            .import_staged_gguf(&staged, "Staged model", Some("test"))
            .unwrap();
        let destination = paths.models.join(&imported.relative_path);
        assert!(!staged.exists());
        assert_eq!(fs::read(&destination).unwrap(), fixture);
        assert_eq!(imported.size_bytes, fixture.len() as u64);
        assert!(imported.sha256.is_some());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_a_catalogued_model_to_its_managed_file() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fixture.extend_from_slice(b"fixture");
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let resolved = manager.model_file_path(&imported.id).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(paths.models.join(format!("{}.gguf", imported.id))).unwrap()
        );
        assert!(resolved.is_file());
        assert!(manager.model_file_path("missing-model").is_err());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_replaced_model_file_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fixture.extend_from_slice(b"fixture");
        fs::write(&source, fixture).unwrap();
        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();

        let managed = paths.models.join(format!("{}.gguf", imported.id));
        fs::remove_file(&managed).unwrap();
        symlink(&source, &managed).unwrap();
        assert!(manager.model_file_path(&imported.id).is_err());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_only_the_core_owned_model_directory() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());

        let resolved = manager.model_mount_path().unwrap();
        assert_eq!(resolved, fs::canonicalize(&paths.models).unwrap());
        let root_path = fs::canonicalize(&paths.root).unwrap();
        assert_eq!(resolved.parent(), Some(root_path.as_path()));

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_replaced_model_directory_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();

        fs::remove_dir(&paths.models).unwrap();
        symlink(&outside, &paths.models).unwrap();
        assert!(manager.model_mount_path().is_err());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_non_gguf_and_symlink_sources() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths, storage.clone());
        let wrong = root.join("model.gguf");
        let mut invalid_header = vec![b'X', b'X', b'X', b'X'];
        invalid_header.extend_from_slice(&3_u32.to_le_bytes());
        invalid_header.extend_from_slice(&[0_u8; 16]);
        fs::write(&wrong, invalid_header).unwrap();
        assert!(manager.import_gguf(&wrong, "model", None).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("linked.gguf");
            symlink(&wrong, &link).unwrap();
            assert!(manager.import_gguf(&link, "model", None).is_err());
        }

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_recovers_a_model_file_quarantined_before_catalogue_deletion() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let original = paths.models.join(format!("{}.gguf", imported.id));
        let quarantine =
            paths
                .models
                .join(format!(".delete-{}-{}.tmp", imported.id, Uuid::new_v4()));
        fs::rename(&original, &quarantine).unwrap();

        assert_eq!(manager.cleanup_stale_deletions().unwrap(), 1);
        assert!(original.is_file());
        assert!(!quarantine.exists());
        assert_eq!(manager.list().unwrap().len(), 1);

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_finishes_removal_when_catalogue_entry_is_already_gone() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let original = paths.models.join(format!("{}.gguf", imported.id));
        let quarantine =
            paths
                .models
                .join(format!(".delete-{}-{}.tmp", imported.id, Uuid::new_v4()));
        fs::rename(&original, &quarantine).unwrap();
        assert!(storage.delete_model(&imported.id).unwrap());

        assert_eq!(manager.cleanup_stale_deletions().unwrap(), 1);
        assert!(!quarantine.exists());
        assert!(manager.list().unwrap().is_empty());

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn startup_refuses_to_restore_a_corrupt_quarantined_model() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let original = paths.models.join(format!("{}.gguf", imported.id));
        let quarantine =
            paths
                .models
                .join(format!(".delete-{}-{}.tmp", imported.id, Uuid::new_v4()));
        fs::rename(&original, &quarantine).unwrap();
        fs::write(&quarantine, b"corrupt").unwrap();

        assert!(manager.cleanup_stale_deletions().is_err());
        assert!(!original.exists());
        assert!(quarantine.is_file());
        assert_eq!(manager.list().unwrap().len(), 1);

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn refuses_to_remove_a_model_while_core_owns_the_data_directory() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let _core_lock = AppProcessLock::acquire(&paths.root).unwrap();
        assert!(matches!(
            manager.remove(&imported.id),
            Err(ModelManagerError::ProcessLock(
                ProcessLockError::AlreadyRunning
            ))
        ));
        assert!(paths.models.join(format!("{}.gguf", imported.id)).is_file());
        assert_eq!(manager.list().unwrap().len(), 1);

        drop(_core_lock);
        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removes_a_model_from_disk_and_catalogue_when_core_is_stopped() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let managed = paths.models.join(format!("{}.gguf", imported.id));
        manager.remove(&imported.id).unwrap();

        assert!(!managed.exists());
        assert!(manager.list().unwrap().is_empty());
        assert!(fs::read_dir(&paths.models).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".delete-")
        }));

        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_to_remove_a_model_while_core_owns_data_directory() {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        let manager = ModelManager::new(paths.clone(), storage.clone());
        let source = root.join("tiny.gguf");
        let mut fixture = Vec::from(&b"GGUF"[..]);
        fixture.extend_from_slice(&3_u32.to_le_bytes());
        fixture.extend_from_slice(&[0_u8; 16]);
        fixture.extend_from_slice(b"fixture");
        fs::write(&source, fixture).unwrap();

        let imported = manager.import_gguf(&source, "Tiny model", None).unwrap();
        let core_lock = AppProcessLock::acquire(&paths.root).unwrap();

        assert!(matches!(
            manager.remove(&imported.id),
            Err(ModelManagerError::ProcessLock(
                ProcessLockError::AlreadyRunning
            ))
        ));
        assert!(manager.model_file_path(&imported.id).unwrap().is_file());

        drop(core_lock);
        drop(manager);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

}
