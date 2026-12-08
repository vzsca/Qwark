use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use fs2::FileExt;
use thiserror::Error;

use crate::file_security::{configure_no_follow, validate_regular_file};

static HELD_LOCKS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[derive(Debug, Error)]
pub enum ProcessLockError {
    #[error(
        "Qwark is already running or another exclusive data operation is active; stop it before continuing"
    )]
    AlreadyRunning,
    #[error("application process lock failed: {0}")]
    Io(#[from] io::Error),
}

/// Holds the exclusive application-data lock for the lifetime of the owner.
///
/// The OS releases the file lock when the process exits. The in-process set
/// additionally prevents a second handle in this process from acquiring the
/// same lock on platforms where file locks are process-scoped.
pub struct AppProcessLock {
    _file: File,
    path: PathBuf,
}

impl AppProcessLock {
    pub fn acquire(data_root: &Path) -> Result<Self, ProcessLockError> {
        let path = data_root.join(".qwark-process.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        configure_no_follow(&mut options);
        let file = options.open(&path)?;
        validate_regular_file(&file)?;
        let path = std::fs::canonicalize(&path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }

        let held = HELD_LOCKS.get_or_init(|| Mutex::new(HashSet::new()));
        {
            let mut held = held
                .lock()
                .map_err(|_| io::Error::other("process lock registry is poisoned"))?;
            if !held.insert(path.clone()) {
                return Err(ProcessLockError::AlreadyRunning);
            }
        }

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file, path }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if let Ok(mut held) = held.lock() {
                    held.remove(&path);
                }
                Err(ProcessLockError::AlreadyRunning)
            }
            Err(error) => {
                if let Ok(mut held) = held.lock() {
                    held.remove(&path);
                }
                Err(ProcessLockError::Io(error))
            }
        }
    }
}

impl Drop for AppProcessLock {
    fn drop(&mut self) {
        if let Some(held) = HELD_LOCKS.get()
            && let Ok(mut held) = held.lock()
        {
            held.remove(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn exclusive_lock_prevents_a_second_owner_until_drop() {
        let root = std::env::temp_dir().join(format!("qwark-process-lock-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        let first = AppProcessLock::acquire(&root).unwrap();
        assert!(matches!(
            AppProcessLock::acquire(&root),
            Err(ProcessLockError::AlreadyRunning)
        ));

        drop(first);
        let second = AppProcessLock::acquire(&root).unwrap();
        drop(second);
        std::fs::remove_dir_all(root).unwrap();
    }
}
