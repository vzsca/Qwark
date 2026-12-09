use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    data_lock::{AppDataLock, AppDataLockError},
    file_security::{restrict_directory_permissions, restrict_file_permissions},
    process_lock::{AppProcessLock, ProcessLockError},
    storage::AppPaths,
};

const BACKUP_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("backup I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("backup database operation failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("backup manifest is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Crypto(#[from] crate::backup_crypto::CryptoBackupError),
    #[error(transparent)]
    ProcessLock(#[from] ProcessLockError),
    #[error(transparent)]
    DataLock(#[from] AppDataLockError),
    #[error("invalid backup: {0}")]
    Invalid(&'static str),
    #[error(
        "restore failed and rollback could not fully recover the previous data; recovery files remain at {0}"
    )]
    RollbackFailed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFile {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    pub created_at_unix: u64,
    pub files: Vec<BackupFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupInfo {
    pub id: String,
    pub created_at_unix: u64,
    pub size_bytes: u64,
    pub files: usize,
}

#[derive(Clone)]
pub struct BackupManager {
    paths: AppPaths,
}

impl BackupManager {
    pub fn new(paths: AppPaths) -> Self {
        Self { paths }
    }

    fn root(&self) -> PathBuf {
        self.paths.root.join("backups")
    }

    pub fn create(&self) -> Result<BackupInfo, BackupError> {
        // Keep the SQLite snapshot and managed files from observing different
        // sides of an import or removal transaction.
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let root = self.root();
        fs::create_dir_all(&root)?;
        if fs::symlink_metadata(&root)?.file_type().is_symlink() {
            return Err(BackupError::Invalid(
                "backup directory must not be a symlink",
            ));
        }
        restrict_directory_permissions(&root)?;

        let database_metadata = fs::symlink_metadata(&self.paths.database)?;
        if database_metadata.file_type().is_symlink() || !database_metadata.is_file() {
            return Err(BackupError::Invalid(
                "application database must be a regular file",
            ));
        }

        let id = format!("backup-{}-{}", now_unix(), Uuid::new_v4().simple());
        let destination = root.join(&id);
        fs::create_dir(&destination)?;
        restrict_directory_permissions(&destination)?;

        let result = (|| {
            let database = destination.join("state.sqlite3");
            let connection = Connection::open_with_flags(
                &self.paths.database,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            connection.busy_timeout(std::time::Duration::from_secs(10))?;
            connection.execute(
                "VACUUM INTO ?1",
                params![database.to_string_lossy().as_ref()],
            )?;
            restrict_file_permissions(&database)?;

            for name in ["models", "logs"] {
                let source = self.paths.root.join(name);
                let target = destination.join(name);
                copy_tree(&source, &target)?;
            }

            let mut files = Vec::new();
            for name in ["state.sqlite3", "models", "logs"] {
                collect_files(&destination, &destination.join(name), &mut files)?;
            }
            files.sort_by(|left, right| left.path.cmp(&right.path));
            let manifest = BackupManifest {
                format_version: BACKUP_FORMAT_VERSION,
                created_at_unix: now_unix(),
                files,
            };
            let manifest_path = destination.join("manifest.json");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&manifest_path)?;
            file.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
            file.sync_all()?;
            restrict_file_permissions(&manifest_path)?;
            info(&id, &manifest)
        })();

        match result {
            Ok(info) => match self.verify(&id) {
                Ok(_) => Ok(info),
                Err(error) => {
                    let _ = fs::remove_dir_all(&destination);
                    Err(error)
                }
            },
            Err(error) => {
                let _ = fs::remove_dir_all(&destination);
                Err(error)
            }
        }
    }

    pub fn list(&self) -> Result<Vec<BackupInfo>, BackupError> {
        let root = self.root();
        if !root.exists() {
            return Ok(Vec::new());
        }
        if fs::symlink_metadata(&root)?.file_type().is_symlink() {
            return Err(BackupError::Invalid(
                "backup directory must not be a symlink",
            ));
        }
        let mut backups = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let metadata = entry.file_type()?;
            if !metadata.is_dir() || metadata.is_symlink() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if let Ok(item) = read_manifest(&entry.path()).and_then(|manifest| info(&id, &manifest))
            {
                backups.push(item);
            }
        }
        backups.sort_by_key(|backup| std::cmp::Reverse(backup.created_at_unix));
        Ok(backups)
    }

    pub fn verify(&self, id: &str) -> Result<BackupInfo, BackupError> {
        let directory = self.backup_path(id)?;
        let manifest = read_manifest(&directory)?;
        if manifest.format_version != BACKUP_FORMAT_VERSION || manifest.files.is_empty() {
            return Err(BackupError::Invalid("unsupported or empty backup manifest"));
        }

        for name in ["models", "logs"] {
            let directory = directory.join(name);
            let metadata = fs::symlink_metadata(&directory)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(BackupError::Invalid(
                    "backup model and log directories must be present",
                ));
            }
        }

        let mut seen = std::collections::BTreeSet::new();
        for item in &manifest.files {
            let relative = Path::new(&item.path);
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                || !seen.insert(item.path.clone())
            {
                return Err(BackupError::Invalid(
                    "backup contains an unsafe or duplicate path",
                ));
            }
            let file_path = directory.join(relative);
            let metadata = fs::symlink_metadata(&file_path)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(BackupError::Invalid("backup entries must be regular files"));
            }
            if metadata.len() != item.size_bytes || sha256_file(&file_path)? != item.sha256 {
                return Err(BackupError::Invalid("backup file integrity check failed"));
            }
        }

        if !seen.contains("state.sqlite3") {
            return Err(BackupError::Invalid("backup database is missing"));
        }
        let mut actual_files = Vec::new();
        for name in ["state.sqlite3", "models", "logs"] {
            collect_files(&directory, &directory.join(name), &mut actual_files)?;
        }
        actual_files.sort_by(|left, right| left.path.cmp(&right.path));
        let mut expected_files = manifest.files.clone();
        expected_files.sort_by(|left, right| left.path.cmp(&right.path));
        if actual_files != expected_files {
            return Err(BackupError::Invalid(
                "backup file set does not match its manifest",
            ));
        }

        let database = Connection::open_with_flags(
            directory.join("state.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let integrity: String =
            database.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(BackupError::Invalid(
                "backup database integrity check failed",
            ));
        }
        info(id, &manifest)
    }

    pub fn restore(&self, id: &str) -> Result<(), BackupError> {
        // Enforce the stop-first requirement at the library boundary so every
        // caller, not only the CLI, is protected from replacing live data.
        let _process_lock = AppProcessLock::acquire(&self.paths.root)?;
        let _data_lock = AppDataLock::acquire(&self.paths.root)?;
        let source = self.backup_path(id)?;
        self.verify(id)?;
        let stage = self.paths.root.join(format!(".restore-{}", Uuid::new_v4()));
        let rollback = self
            .paths
            .root
            .join(format!(".rollback-{}", Uuid::new_v4()));
        // These directories temporarily contain both the incoming backup and
        // the previous installation. Restrict them before copying any data.
        create_private_directory(&stage)?;
        create_private_directory(&rollback)?;
        let names = ["state.sqlite3", "models", "logs", "cache"];
        let mut moved_old: Vec<&str> = Vec::new();
        let mut installed: Vec<&str> = Vec::new();

        let result = (|| {
            for name in ["state.sqlite3", "models", "logs"] {
                let from = source.join(name);
                let to = stage.join(name);
                if from.is_dir() {
                    copy_tree(&from, &to)?;
                } else {
                    fs::copy(&from, &to)?;
                    restrict_file_permissions(&to)?;
                }
            }
            // Cache data is deliberately not backed up; restore starts with an
            // empty cache so no stale artifacts survive a database rollback.
            fs::create_dir(stage.join("cache"))?;
            restrict_directory_permissions(&stage.join("cache"))?;

            // Preserve the current installation until every replacement is
            // staged. Any failed rename is rolled back below.
            for name in names {
                let current = self.paths.root.join(name);
                if let Ok(metadata) = fs::symlink_metadata(&current) {
                    if metadata.file_type().is_symlink() {
                        return Err(BackupError::Invalid(
                            "refusing to replace a symlink in the application data directory",
                        ));
                    }
                    fs::rename(&current, rollback.join(name))?;
                    moved_old.push(name);
                }
            }
            for name in names {
                fs::rename(stage.join(name), self.paths.root.join(name))?;
                installed.push(name);
            }
            Ok(())
        })();

        let _ = fs::remove_dir_all(&stage);
        match result {
            Ok(()) => {
                let _ = fs::remove_dir_all(&rollback);
                let _ = fs::remove_file(self.paths.database.with_extension("sqlite3-wal"));
                let _ = fs::remove_file(self.paths.database.with_extension("sqlite3-shm"));
                Ok(())
            }
            Err(error) => {
                for name in installed.iter().rev() {
                    let target = self.paths.root.join(name);
                    if target.is_dir() {
                        let _ = fs::remove_dir_all(&target);
                    } else {
                        let _ = fs::remove_file(&target);
                    }
                }
                let mut rollback_failed = false;
                for name in moved_old.iter().rev() {
                    if fs::rename(rollback.join(name), self.paths.root.join(name)).is_err() {
                        rollback_failed = true;
                    }
                }
                if rollback_failed {
                    Err(BackupError::RollbackFailed(rollback.display().to_string()))
                } else {
                    let _ = fs::remove_dir_all(&rollback);
                    Err(error)
                }
            }
        }
    }

    pub(crate) fn backup_root(&self) -> PathBuf {
        self.root()
    }

    pub(crate) fn verified_backup_path(&self, id: &str) -> Result<PathBuf, BackupError> {
        self.backup_path(id)
    }

    fn backup_path(&self, id: &str) -> Result<PathBuf, BackupError> {
        if id.len() > 96
            || !id.starts_with("backup-")
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(BackupError::Invalid("invalid backup identifier"));
        }
        let root = self.root();
        if fs::symlink_metadata(&root)?.file_type().is_symlink() {
            return Err(BackupError::Invalid(
                "backup directory must not be a symlink",
            ));
        }
        let path = root.join(id);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(BackupError::Invalid("backup must be a real directory"));
        }
        Ok(path)
    }
}

fn create_private_directory(path: &Path) -> Result<(), BackupError> {
    fs::create_dir(path)?;
    if let Err(error) = restrict_directory_permissions(path) {
        let _ = fs::remove_dir(path);
        return Err(error.into());
    }
    Ok(())
}

fn read_manifest(directory: &Path) -> Result<BackupManifest, BackupError> {
    let path = directory.join("manifest.json");
    let metadata = fs::symlink_metadata(&path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 4 * 1024 * 1024
    {
        return Err(BackupError::Invalid("invalid backup manifest file"));
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn info(id: &str, manifest: &BackupManifest) -> Result<BackupInfo, BackupError> {
    let size_bytes = manifest.files.iter().try_fold(0_u64, |total, file| {
        total
            .checked_add(file.size_bytes)
            .ok_or(BackupError::Invalid("backup size overflow"))
    })?;
    Ok(BackupInfo {
        id: id.to_owned(),
        created_at_unix: manifest.created_at_unix,
        size_bytes,
        files: manifest.files.len(),
    })
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), BackupError> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(BackupError::Invalid(
            "backup source must be a real directory",
        ));
    }
    fs::create_dir_all(destination)?;
    restrict_directory_permissions(destination)?;
    let is_model_directory = source.file_name().is_some_and(|name| name == "models");
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let filename = entry.file_name();
        if is_model_directory
            && filename
                .to_str()
                .is_some_and(|name| name.starts_with(".upload-") && name.ends_with(".tmp"))
        {
            // Multipart uploads are intentionally not catalogue entries and
            // may still be incomplete while a backup is requested.
            continue;
        }
        let kind = entry.file_type()?;
        let target = destination.join(filename);
        if kind.is_symlink() {
            return Err(BackupError::Invalid(
                "symbolic links are not allowed in backups",
            ));
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
            restrict_file_permissions(&target)?;
        } else {
            return Err(BackupError::Invalid(
                "special files are not allowed in backups",
            ));
        }
    }
    Ok(())
}

fn collect_files(
    root: &Path,
    current: &Path,
    output: &mut Vec<BackupFile>,
) -> Result<(), BackupError> {
    let metadata = fs::symlink_metadata(current)?;
    if metadata.file_type().is_symlink() {
        return Err(BackupError::Invalid(
            "symbolic links are not allowed in backups",
        ));
    }
    if metadata.is_file() {
        let relative = current
            .strip_prefix(root)
            .map_err(|_| BackupError::Invalid("backup path escaped root"))?;
        output.push(BackupFile {
            path: relative.to_string_lossy().replace('\\', "/"),
            size_bytes: metadata.len(),
            sha256: sha256_file(current)?,
        });
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(BackupError::Invalid(
            "special files are not allowed in backups",
        ));
    }
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        collect_files(root, &entry.path(), output)?;
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, BackupError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::AppPaths;

    #[cfg(unix)]
    #[test]
    fn restore_work_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("qwark-private-restore-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let private = root.join("restore-stage");
        create_private_directory(&private).unwrap();

        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o700
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backup_can_be_created_verified_and_restored() {
        let root = std::env::temp_dir().join(format!("qwark-backup-test-{}", Uuid::new_v4()));
        let paths = AppPaths::under(&root).unwrap();
        let storage = crate::storage::AppStorage::open(&paths).unwrap();
        fs::write(paths.models.join("sample.gguf"), b"model-data").unwrap();
        fs::write(
            paths.models.join(".upload-interrupted.tmp"),
            b"partial-upload",
        )
        .unwrap();
        fs::write(paths.logs.join("audit.jsonl"), b"event").unwrap();
        let manager = BackupManager::new(paths.clone());
        let backup = manager.create().unwrap();
        assert_eq!(manager.verify(&backup.id).unwrap().files, 3);
        assert!(
            !paths
                .root
                .join("backups")
                .join(&backup.id)
                .join("models/.upload-interrupted.tmp")
                .exists()
        );
        drop(storage);

        fs::write(paths.models.join("sample.gguf"), b"changed").unwrap();
        fs::write(paths.cache.join("stale"), b"stale-cache").unwrap();
        manager.restore(&backup.id).unwrap();
        assert_eq!(
            fs::read(paths.models.join("sample.gguf")).unwrap(),
            b"model-data"
        );
        assert!(!paths.cache.join("stale").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restore_refuses_to_run_while_core_owns_the_data_directory() {
        let root = std::env::temp_dir().join(format!("qwark-backup-lock-test-{}", Uuid::new_v4()));
        let paths = AppPaths::under(&root).unwrap();
        let storage = crate::storage::AppStorage::open(&paths).unwrap();
        let manager = BackupManager::new(paths.clone());
        let backup = manager.create().unwrap();
        let _core_lock = AppProcessLock::acquire(&paths.root).unwrap();

        assert!(matches!(
            manager.restore(&backup.id),
            Err(BackupError::ProcessLock(ProcessLockError::AlreadyRunning))
        ));

        drop(_core_lock);
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn backup_verification_detects_tampering() {
        let root = std::env::temp_dir().join(format!("qwark-backup-tamper-{}", Uuid::new_v4()));
        let paths = AppPaths::under(&root).unwrap();
        let storage = crate::storage::AppStorage::open(&paths).unwrap();
        fs::write(paths.logs.join("audit.jsonl"), b"event").unwrap();
        let manager = BackupManager::new(paths.clone());
        let backup = manager.create().unwrap();
        fs::write(
            paths
                .root
                .join("backups")
                .join(&backup.id)
                .join("logs/audit.jsonl"),
            b"tampered",
        )
        .unwrap();
        assert!(manager.verify(&backup.id).is_err());
        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }
}
