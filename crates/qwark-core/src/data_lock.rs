use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
    sync::{Mutex, MutexGuard, OnceLock},
};

use fs2::FileExt;
use thiserror::Error;

use crate::file_security::{configure_no_follow, validate_regular_file};

static LOCAL_DATA_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Error)]
pub enum AppDataLockError {
    #[error("application data lock failed: {0}")]
    Io(#[from] io::Error),
    #[error("application data lock registry is poisoned")]
    Poisoned,
}

/// Serializes filesystem/catalogue mutations with backup snapshots across
/// threads and Qwark processes. Unlike AppProcessLock, this lock is short-lived
/// and may be acquired while the Core server is running.
pub struct AppDataLock {
    _file: File,
    _local_guard: MutexGuard<'static, ()>,
}

impl AppDataLock {
    pub fn acquire(data_root: &Path) -> Result<Self, AppDataLockError> {
        let local_guard = LOCAL_DATA_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .map_err(|_| AppDataLockError::Poisoned)?;

        let path = data_root.join(".qwark-data.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        configure_no_follow(&mut options);
        let file = options.open(&path)?;
        let metadata = validate_regular_file(&file)?;
        if !metadata.is_file() {
            return Err(AppDataLockError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "application data lock must be a regular file",
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
        }
        FileExt::lock_exclusive(&file)?;
        Ok(Self {
            _file: file,
            _local_guard: local_guard,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc, thread, time::Duration};
    use uuid::Uuid;

    #[test]
    fn data_lock_serializes_threads_and_releases_after_drop() {
        let root = std::env::temp_dir().join(format!("qwark-data-lock-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();

        let first = AppDataLock::acquire(&root).unwrap();
        let thread_root = root.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _second = AppDataLock::acquire(&thread_root).unwrap();
            acquired_tx.send(()).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(first);
        acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();

        fs::remove_dir_all(root).unwrap();
    }
}
