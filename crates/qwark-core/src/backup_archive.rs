//! Portable encrypted backup package import/export.
//!
//! The package format is deliberately simple and bounded: a fixed magic/version,
//! a bounded JSON manifest, then each regular file's bytes in manifest order.
//! The whole package is wrapped by the authenticated streaming envelope.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    backup::{BackupError, BackupManager, BackupManifest},
    backup_crypto,
    file_security::{restrict_directory_permissions, restrict_file_permissions},
};

const PACKAGE_MAGIC: &[u8; 8] = b"QWARKPKG";
const PACKAGE_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_FILE_COUNT: usize = 100_000;
const MAX_TOTAL_BYTES: u64 = 1_u64 << 40;
const COPY_BUFFER_SIZE: usize = 64 * 1024;

pub fn export_encrypted(
    manager: &BackupManager,
    backup_id: &str,
    destination: &Path,
    password: &[u8],
) -> Result<(), BackupError> {
    manager.verify(backup_id)?;
    let source = manager.verified_backup_path(backup_id)?;
    let root = manager.backup_root();
    let work = root.join(format!(".encrypted-export-{}", Uuid::new_v4()));
    create_private_directory(&work)?;
    let plaintext = work.join("package.tmp");
    let mut created_output = false;
    let result = (|| {
        let mut package = create_private_file(&plaintext)?;
        write_package(&source, &mut package)?;
        package.sync_all()?;

        let mut input = File::open(&plaintext)?;
        let mut output = create_private_file(destination)?;
        created_output = true;
        if let Err(error) = backup_crypto::encrypt(&mut input, &mut output, password) {
            let _ = fs::remove_file(destination);
            return Err(BackupError::Crypto(error));
        }
        output.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    if result.is_err() && created_output {
        let _ = fs::remove_file(destination);
    }
    result
}

pub fn import_encrypted(
    manager: &BackupManager,
    source: &Path,
    password: &[u8],
) -> Result<String, BackupError> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(BackupError::Invalid(
            "encrypted backup must be a regular file",
        ));
    }
    let root = manager.backup_root();
    fs::create_dir_all(&root)?;
    if fs::symlink_metadata(&root)?.file_type().is_symlink() {
        return Err(BackupError::Invalid(
            "backup directory must not be a symlink",
        ));
    }
    restrict_directory_permissions(&root)?;
    let work = root.join(format!(".encrypted-import-{}", Uuid::new_v4()));
    create_private_directory(&work)?;
    let plaintext = work.join("package.tmp");
    let imported = root.join(format!("backup-import-{}", Uuid::new_v4().simple()));
    let result = (|| {
        let mut input = File::open(source)?;
        let mut output = create_private_file(&plaintext)?;
        {
            let mut limited = LimitedWriter {
                inner: &mut output,
                written: 0,
                limit: MAX_TOTAL_BYTES + MAX_MANIFEST_BYTES + 16,
            };
            if let Err(error) = backup_crypto::decrypt(&mut input, &mut limited, password) {
                return Err(BackupError::Crypto(error));
            }
        }
        output.sync_all()?;
        drop(output);

        create_private_directory(&imported)?;
        read_package(&plaintext, &imported)?;
        let id = imported.file_name().unwrap().to_string_lossy().into_owned();
        manager.verify(&id)?;
        Ok(id)
    })();
    let _ = fs::remove_dir_all(&work);
    match result {
        Ok(id) => Ok(id),
        Err(error) => {
            let _ = fs::remove_dir_all(&imported);
            Err(error)
        }
    }
}

fn write_package(source: &Path, output: &mut File) -> Result<(), BackupError> {
    let manifest_path = source.join("manifest.json");
    let manifest_metadata = fs::symlink_metadata(&manifest_path)?;
    if manifest_metadata.file_type().is_symlink()
        || !manifest_metadata.is_file()
        || manifest_metadata.len() > MAX_MANIFEST_BYTES
    {
        return Err(BackupError::Invalid("invalid backup manifest"));
    }
    let manifest = fs::read(&manifest_path)?;
    let length = u32::try_from(manifest.len())
        .map_err(|_| BackupError::Invalid("backup manifest is too large"))?;
    output.write_all(PACKAGE_MAGIC)?;
    output.write_all(&PACKAGE_VERSION.to_be_bytes())?;
    output.write_all(&length.to_be_bytes())?;
    output.write_all(&manifest)?;

    let parsed: BackupManifest = serde_json::from_slice(&manifest)?;
    validate_manifest(&parsed)?;
    let mut buffer = [0u8; COPY_BUFFER_SIZE];
    for item in &parsed.files {
        let path = source.join(&item.path);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.len() != item.size_bytes
        {
            return Err(BackupError::Invalid(
                "backup changed during encrypted export",
            ));
        }
        let mut file = File::open(path)?;
        let mut remaining = item.size_bytes;
        while remaining > 0 {
            let amount = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
            let read = file.read(&mut buffer[..amount])?;
            if read == 0 {
                return Err(BackupError::Invalid("backup file changed during export"));
            }
            output.write_all(&buffer[..read])?;
            remaining -= read as u64;
        }
        let mut trailing = [0u8; 1];
        if file.read(&mut trailing)? != 0 {
            return Err(BackupError::Invalid("backup file grew during export"));
        }
    }
    Ok(())
}

fn read_package(source: &Path, destination: &Path) -> Result<(), BackupError> {
    let mut input = File::open(source)?;
    let mut fixed = [0u8; 16];
    input.read_exact(&mut fixed)?;
    if &fixed[..8] != PACKAGE_MAGIC
        || u32::from_be_bytes(fixed[8..12].try_into().unwrap()) != PACKAGE_VERSION
    {
        return Err(BackupError::Invalid("unsupported encrypted backup package"));
    }
    let manifest_len = u32::from_be_bytes(fixed[12..16].try_into().unwrap()) as u64;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_BYTES {
        return Err(BackupError::Invalid(
            "invalid encrypted backup manifest size",
        ));
    }
    let mut manifest_bytes = vec![0u8; manifest_len as usize];
    input.read_exact(&mut manifest_bytes)?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)?;
    validate_manifest(&manifest)?;

    fs::create_dir(destination.join("models"))?;
    restrict_directory_permissions(&destination.join("models"))?;
    fs::create_dir(destination.join("logs"))?;
    restrict_directory_permissions(&destination.join("logs"))?;

    let mut buffer = [0u8; COPY_BUFFER_SIZE];
    for item in &manifest.files {
        let relative = Path::new(&item.path);
        let target = destination.join(relative);
        let parent = target
            .parent()
            .ok_or(BackupError::Invalid("invalid backup path"))?;
        fs::create_dir_all(parent)?;
        restrict_directory_permissions(parent)?;
        let mut file = create_private_file(&target)?;
        let mut hasher = Sha256::new();
        let mut remaining = item.size_bytes;
        while remaining > 0 {
            let amount = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
            input.read_exact(&mut buffer[..amount])?;
            file.write_all(&buffer[..amount])?;
            hasher.update(&buffer[..amount]);
            remaining -= amount as u64;
        }
        file.sync_all()?;
        let actual = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if actual != item.sha256 {
            return Err(BackupError::Invalid("encrypted backup file hash mismatch"));
        }
    }
    let mut trailing = [0u8; 1];
    if input.read(&mut trailing)? != 0 {
        return Err(BackupError::Invalid(
            "encrypted backup package has trailing data",
        ));
    }
    let manifest_path = destination.join("manifest.json");
    let mut output = create_private_file(&manifest_path)?;
    output.write_all(&manifest_bytes)?;
    output.sync_all()?;
    Ok(())
}

fn validate_manifest(manifest: &BackupManifest) -> Result<(), BackupError> {
    if manifest.format_version != 1
        || manifest.files.is_empty()
        || manifest.files.len() > MAX_FILE_COUNT
    {
        return Err(BackupError::Invalid(
            "unsupported or oversized backup manifest",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total = 0u64;
    let mut has_database = false;
    for item in &manifest.files {
        let relative = Path::new(&item.path);
        if item.path.len() > 4096
            || relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || !seen.insert(item.path.as_str())
            || !(item.path == "state.sqlite3"
                || item.path.starts_with("models/")
                || item.path.starts_with("logs/"))
            || item.sha256.len() != 64
            || !item.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(BackupError::Invalid(
                "backup manifest contains an unsafe path or hash",
            ));
        }
        has_database |= item.path == "state.sqlite3";
        total = total
            .checked_add(item.size_bytes)
            .ok_or(BackupError::Invalid("backup size overflow"))?;
        if total > MAX_TOTAL_BYTES {
            return Err(BackupError::Invalid(
                "backup exceeds the maximum import size",
            ));
        }
    }
    if !has_database {
        return Err(BackupError::Invalid("backup database is missing"));
    }
    Ok(())
}

fn create_private_file(path: &Path) -> Result<File, BackupError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // Set restrictive Unix permissions in open(2) itself. Applying chmod
    // after creation leaves a window where local users may read the file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    if let Err(error) = restrict_file_permissions(path) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    Ok(file)
}

fn create_private_directory(path: &Path) -> Result<(), BackupError> {
    fs::create_dir(path)?;
    if let Err(error) = restrict_directory_permissions(path) {
        let _ = fs::remove_dir(path);
        return Err(error.into());
    }
    Ok(())
}

struct LimitedWriter<'a, W> {
    inner: &'a mut W,
    written: u64,
    limit: u64,
}

impl<W: Write> Write for LimitedWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.written.saturating_add(buffer.len() as u64) > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decrypted backup exceeds import limit",
            ));
        }
        let written = self.inner.write(buffer)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{AppPaths, AppStorage};

    const PASSWORD: &[u8] = b"portable-backup-passphrase";

    #[test]
    fn encrypted_export_import_roundtrip_and_wrong_password_rejection() {
        let root = std::env::temp_dir().join(format!("qwark-encrypted-archive-{}", Uuid::new_v4()));
        let paths = AppPaths::under(&root).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        fs::write(paths.models.join("sample.gguf"), b"model payload").unwrap();
        fs::write(paths.logs.join("audit.jsonl"), b"audit payload").unwrap();
        let manager = BackupManager::new(paths.clone());
        let original = manager.create().unwrap();
        let encrypted = root.join("portable.qwarkenc");

        export_encrypted(&manager, &original.id, &encrypted, PASSWORD).unwrap();
        let imported = import_encrypted(&manager, &encrypted, PASSWORD).unwrap();
        let verified = manager.verify(&imported).unwrap();
        assert_eq!(verified.files, original.files);
        assert_eq!(
            fs::read(
                paths
                    .root
                    .join("backups")
                    .join(&imported)
                    .join("models/sample.gguf"),
            )
            .unwrap(),
            b"model payload"
        );
        assert!(import_encrypted(&manager, &encrypted, b"wrong-password").is_err());

        drop(storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn newly_created_backup_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("qwark-private-file-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = root.join("secret.qwarkenc");
        let file = create_private_file(&path).unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        drop(file);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_manifest_path_traversal() {
        let manifest = BackupManifest {
            format_version: 1,
            created_at_unix: 1,
            files: vec![
                crate::backup::BackupFile {
                    path: "state.sqlite3".into(),
                    size_bytes: 0,
                    sha256: "0".repeat(64),
                },
                crate::backup::BackupFile {
                    path: "models/../outside".into(),
                    size_bytes: 0,
                    sha256: "0".repeat(64),
                },
            ],
        };
        assert!(validate_manifest(&manifest).is_err());
    }
}
