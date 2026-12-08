use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

#[cfg(unix)]
use std::fs;

use fs2::FileExt;
use thiserror::Error;

use crate::file_security::{configure_no_follow, validate_regular_file};

#[derive(Debug, Error)]
pub enum ProcessLockError {
    #[error("Qwark is already running with this data directory; stop it before restoring a backup")]
    AlreadyRunning,
    #[error("application process lock failed: {0}")]
    Io(#[from] io::Error),
}

/// Holds the exclusive application-data lock for the lifetime of the owner.
///
/// The lock file is intentionally persistent; the OS releases the lock when
/// the process exits, so stale files do not prevent a later startup.
pub struct AppProcessLock {
    _file: File,
}

impl AppProcessLock {
    pub fn acquire(data_root: &Path) -> Result<Self, ProcessLockError> {
        let path = data_root.join(".qwark-process.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        configure_no_follow(&mut options);
        let file = options.open(&path)?;
        validate_regular_file(&file)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Err(ProcessLockError::AlreadyRunning)
            }
            Err(error) => Err(ProcessLockError::Io(error)),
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
        fs::create_dir_all(&root).unwrap();

        let first = AppProcessLock::acquire(&root).unwrap();
        assert!(matches!(
            AppProcessLock::acquire(&root),
            Err(ProcessLockError::AlreadyRunning)
        ));

        drop(first);
        let second = AppProcessLock::acquire(&root).unwrap();
        drop(second);
        fs::remove_dir_all(root).unwrap();
    }
}
