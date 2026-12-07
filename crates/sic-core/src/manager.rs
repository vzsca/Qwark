use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io,
    io::Read,
    path::{Path, PathBuf},
};

use fs2::FileExt;
use thiserror::Error;

use crate::{
    file_security::{configure_no_follow, validate_regular_file},
    manifest::{ComponentManifest, MAX_MANIFEST_BYTES, parse_manifest, valid_id},
    permission_store::{PermissionStore, PermissionStoreError},
};

const MAX_PACKAGE_FILES: usize = 2_048;
const MAX_PACKAGE_ENTRIES: usize = 8_192;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PACKAGE_DEPTH: usize = 32;

#[derive(Debug, Error)]
pub enum ComponentManagerError {
    #[error("filesystem operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("invalid component manifest: {0}")]
    InvalidManifest(String),
    #[error("component '{0}' is already installed")]
    AlreadyInstalled(String),
    #[error("dependency '{dependency}' required by '{component}' is not installed")]
    MissingDependency {
        component: String,
        dependency: String,
    },
    #[error("dependency cycle detected: {0}")]
    DependencyCycle(String),
    #[error("component '{component}' is required by installed component '{dependent}'")]
    InUse {
        component: String,
        dependent: String,
    },
    #[error("component package contains a symbolic link or unsupported file type: {0}")]
    UnsupportedEntry(PathBuf),
    #[error("component package exceeds the installation size, entry-count or file-count limit")]
    PackageTooLarge,
    #[error("component manifest exceeds the 1 MiB size limit")]
    ManifestTooLarge,
    #[error("component package exceeds the maximum directory nesting depth")]
    PackageTooDeep,
    #[error("component package source and installation destination must be separate")]
    InvalidSource,
    #[error("component '{0}' is not installed")]
    NotInstalled(String),
    #[error("permission cleanup failed: {0}")]
    PermissionStore(#[from] PermissionStoreError),
}

#[derive(Debug, Clone)]
pub struct InstalledComponent {
    pub manifest: ComponentManifest,
    pub directory: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ComponentManager {
    root: PathBuf,
}

impl ComponentManager {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Serializes package installation and removal across Qwark processes.
    /// The lock file lives inside the canonical component root and is never
    /// interpreted as an installed component.
    fn acquire_root_lock(root: &Path) -> Result<File, ComponentManagerError> {
        let lock_path = root.join(".qwark-manager.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        configure_no_follow(&mut options);
        let file = options.open(&lock_path)?;
        let metadata = validate_regular_file(&file)?;
        if !metadata.is_file() {
            return Err(ComponentManagerError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "component manager lock must be a regular file",
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(ComponentManagerError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "component manager lock must be owner-only",
                )));
            }
        }
        FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    /// Installs a local package directory. The package is copied to a staging
    /// directory and atomically renamed only after validation and copy succeed.
    /// No component code is executed and no permission is granted.
    pub fn install(&self, source: &Path) -> Result<InstalledComponent, ComponentManagerError> {
        let source = source.canonicalize()?;
        if !source.is_dir() {
            return Err(ComponentManagerError::InvalidSource);
        }

        fs::create_dir_all(&self.root)?;
        let root = self.root.canonicalize()?;
        let _root_lock = Self::acquire_root_lock(&root)?;
        if source.starts_with(&root) || root.starts_with(&source) {
            return Err(ComponentManagerError::InvalidSource);
        }

        let manifest_path = ["component.yaml", "component.yml"]
            .iter()
            .map(|name| source.join(name))
            .find(|path| path.exists())
            .ok_or_else(|| {
                ComponentManagerError::InvalidManifest(
                    "component.yaml or component.yml is required".into(),
                )
            })?;
        let manifest_type = fs::symlink_metadata(&manifest_path)?.file_type();
        if !manifest_type.is_file() || manifest_type.is_symlink() {
            return Err(ComponentManagerError::UnsupportedEntry(manifest_path));
        }
        let manifest_text = read_bounded_file(&manifest_path, MAX_MANIFEST_BYTES)?;
        let manifest =
            parse_manifest(&manifest_text).map_err(ComponentManagerError::InvalidManifest)?;

        let installed = self.list()?;
        if installed.contains_key(&manifest.id) {
            return Err(ComponentManagerError::AlreadyInstalled(manifest.id));
        }

        for dependency in &manifest.dependencies {
            if !installed.contains_key(dependency) {
                return Err(ComponentManagerError::MissingDependency {
                    component: manifest.id.clone(),
                    dependency: dependency.clone(),
                });
            }
        }

        let destination = root.join(&manifest.id);
        let staging = root.join(format!(".{}.installing", manifest.id));
        match fs::symlink_metadata(&destination) {
            Ok(_) => return Err(ComponentManagerError::AlreadyInstalled(manifest.id)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match fs::symlink_metadata(&staging) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(ComponentManagerError::UnsupportedEntry(staging));
            }
            Ok(_) => fs::remove_dir_all(&staging)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        create_private_dir(&staging)?;
        let mut budget = CopyBudget::default();
        if let Err(error) = copy_package(&source, &staging, &mut budget, 0) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        let staged_manifest_path = staging.join(
            manifest_path
                .file_name()
                .ok_or(ComponentManagerError::InvalidSource)?,
        );
        let staged_manifest = fs::symlink_metadata(&staged_manifest_path)?;
        if !staged_manifest.is_file()
            || staged_manifest.file_type().is_symlink()
            || staged_manifest.len() > MAX_MANIFEST_BYTES
        {
            let _ = fs::remove_dir_all(&staging);
            return Err(ComponentManagerError::InvalidManifest(
                "staged manifest failed validation".into(),
            ));
        }
        let staged_text = read_bounded_file(&staged_manifest_path, MAX_MANIFEST_BYTES)?;
        let staged_parsed =
            parse_manifest(&staged_text).map_err(ComponentManagerError::InvalidManifest)?;
        if staged_parsed != manifest {
            let _ = fs::remove_dir_all(&staging);
            return Err(ComponentManagerError::InvalidManifest(
                "staged manifest changed after package validation".into(),
            ));
        }

        if let Err(error) = fs::rename(&staging, &destination) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error.into());
        }

        Ok(InstalledComponent {
            manifest,
            directory: destination,
        })
    }

    pub fn list(&self) -> Result<BTreeMap<String, InstalledComponent>, ComponentManagerError> {
        let mut components = BTreeMap::new();
        if !self.root.exists() {
            return Ok(components);
        }

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_id(&name) {
                continue;
            }
            let directory = entry.path();
            let path = ["component.yaml", "component.yml"]
                .iter()
                .map(|name| directory.join(name))
                .find(|candidate| candidate.exists())
                .unwrap_or_else(|| directory.join("component.yaml"));
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !metadata.file_type().is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() > MAX_MANIFEST_BYTES
            {
                continue;
            }
            let contents = match read_bounded_file(&path, MAX_MANIFEST_BYTES) {
                Ok(contents) => contents,
                Err(_) => continue,
            };
            let manifest = match parse_manifest(&contents) {
                Ok(manifest) => manifest,
                Err(_) => continue,
            };
            if manifest.id != name {
                continue;
            }
            components.insert(
                name,
                InstalledComponent {
                    manifest,
                    directory: entry.path(),
                },
            );
        }
        Ok(components)
    }

    /// Returns dependencies before dependents. It fails on missing dependencies
    /// and cycles instead of returning a partially ordered result.
    pub fn installation_order(&self) -> Result<Vec<String>, ComponentManagerError> {
        let installed = self.list()?;
        let mut visited = BTreeSet::new();
        let mut visiting = BTreeSet::new();
        let mut order = Vec::new();

        fn visit(
            id: &str,
            installed: &BTreeMap<String, InstalledComponent>,
            visited: &mut BTreeSet<String>,
            visiting: &mut BTreeSet<String>,
            order: &mut Vec<String>,
        ) -> Result<(), ComponentManagerError> {
            if visited.contains(id) {
                return Ok(());
            }
            if !visiting.insert(id.to_owned()) {
                return Err(ComponentManagerError::DependencyCycle(id.to_owned()));
            }

            let component = installed
                .get(id)
                .ok_or_else(|| ComponentManagerError::NotInstalled(id.to_owned()))?;

            for dependency in &component.manifest.dependencies {
                if !installed.contains_key(dependency) {
                    return Err(ComponentManagerError::MissingDependency {
                        component: id.to_owned(),
                        dependency: dependency.clone(),
                    });
                }
                visit(dependency, installed, visited, visiting, order)?;
            }

            visiting.remove(id);
            visited.insert(id.to_owned());
            order.push(id.to_owned());
            Ok(())
        }

        for id in installed.keys() {
            visit(id, &installed, &mut visited, &mut visiting, &mut order)?;
        }
        Ok(order)
    }

    #[allow(dead_code)]
    pub(crate) fn uninstall(&self, id: &str) -> Result<(), ComponentManagerError> {
        self.uninstall_inner(id, None)
    }

    pub fn uninstall_with_permission_store(
        &self,
        id: &str,
        permissions: &PermissionStore,
    ) -> Result<(), ComponentManagerError> {
        self.uninstall_inner(id, Some(permissions))
    }

    fn uninstall_inner(
        &self,
        id: &str,
        permissions: Option<&PermissionStore>,
    ) -> Result<(), ComponentManagerError> {
        if !valid_id(id) {
            return Err(ComponentManagerError::NotInstalled(id.to_owned()));
        }
        let root = self.root.canonicalize().map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ComponentManagerError::NotInstalled(id.to_owned())
            } else {
                ComponentManagerError::Io(error)
            }
        })?;
        let _root_lock = Self::acquire_root_lock(&root)?;
        let installed = self.list()?;
        let target = root.join(id);
        let target_metadata = fs::symlink_metadata(&target).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ComponentManagerError::NotInstalled(id.to_owned())
            } else {
                ComponentManagerError::Io(error)
            }
        })?;
        if target_metadata.file_type().is_symlink() || !target_metadata.is_dir() {
            return Err(ComponentManagerError::NotInstalled(id.to_owned()));
        }

        if let Some(dependent) = installed.values().find(|component| {
            component
                .manifest
                .dependencies
                .iter()
                .any(|dependency| dependency == id)
        }) {
            return Err(ComponentManagerError::InUse {
                component: id.to_owned(),
                dependent: dependent.manifest.id.clone(),
            });
        }

        if let Some(permissions) = permissions {
            permissions.forget_component(id)?;
        }
        fs::remove_dir_all(target)?;
        Ok(())
    }
}

#[derive(Default)]
struct CopyBudget {
    files: usize,
    entries: usize,
    bytes: u64,
}

fn copy_package(
    source: &Path,
    destination: &Path,
    budget: &mut CopyBudget,
    depth: usize,
) -> Result<(), ComponentManagerError> {
    if depth > MAX_PACKAGE_DEPTH {
        return Err(ComponentManagerError::PackageTooDeep);
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        budget.entries += 1;
        if budget.entries > MAX_PACKAGE_ENTRIES {
            return Err(ComponentManagerError::PackageTooLarge);
        }
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());

        if file_type.is_symlink() {
            return Err(ComponentManagerError::UnsupportedEntry(entry.path()));
        } else if file_type.is_dir() {
            create_private_dir(&target)?;
            copy_package(&entry.path(), &target, budget, depth + 1)?;
        } else if file_type.is_file() {
            budget.files += 1;
            let file_size = entry.metadata()?.len();
            budget.bytes = budget.bytes.saturating_add(file_size);
            if budget.files > MAX_PACKAGE_FILES || budget.bytes > MAX_PACKAGE_BYTES {
                return Err(ComponentManagerError::PackageTooLarge);
            }
            copy_regular_file(&entry.path(), &target, file_size)?;
        } else {
            return Err(ComponentManagerError::UnsupportedEntry(entry.path()));
        }
    }
    Ok(())
}

fn read_bounded_file(path: &Path, limit: u64) -> Result<String, ComponentManagerError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ComponentManagerError::UnsupportedEntry(path.to_path_buf()));
    }
    if metadata.len() > limit {
        return Err(ComponentManagerError::ManifestTooLarge);
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    configure_no_follow(&mut options);
    let file = options.open(path)?;
    let opened_metadata = validate_regular_file(&file)?;
    if opened_metadata.len() > limit {
        return Err(ComponentManagerError::ManifestTooLarge);
    }
    let mut bytes = Vec::with_capacity(opened_metadata.len() as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(ComponentManagerError::ManifestTooLarge);
    }
    String::from_utf8(bytes)
        .map_err(|error| ComponentManagerError::InvalidManifest(error.to_string()))
}

fn create_private_dir(path: &Path) -> Result<(), ComponentManagerError> {
    fs::create_dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn copy_regular_file(
    source: &Path,
    destination: &Path,
    expected_len: u64,
) -> Result<(), ComponentManagerError> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ComponentManagerError::UnsupportedEntry(
            source.to_path_buf(),
        ));
    }
    let mut source_options = fs::OpenOptions::new();
    source_options.read(true);
    configure_no_follow(&mut source_options);
    let input = source_options.open(source)?;
    let opened_metadata = validate_regular_file(&input)?;
    if opened_metadata.len() != expected_len {
        return Err(ComponentManagerError::PackageTooLarge);
    }
    let mut destination_options = fs::OpenOptions::new();
    destination_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        destination_options.mode(0o600);
    }
    configure_no_follow(&mut destination_options);
    let mut output = destination_options.open(destination)?;
    let copied = io::copy(&mut input.take(expected_len.saturating_add(1)), &mut output)?;
    if copied != expected_len {
        let _ = fs::remove_file(destination);
        return Err(ComponentManagerError::PackageTooLarge);
    }
    output.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qwark-{label}-{}-{nonce}", std::process::id()))
    }

    fn write_package(root: &Path, id: &str, dependencies: &[&str]) -> PathBuf {
        let package = root.join(format!("src-{id}"));
        fs::create_dir_all(&package).unwrap();
        let deps = if dependencies.is_empty() {
            "[]".to_owned()
        } else {
            format!(
                "[{}]",
                dependencies
                    .iter()
                    .map(|dependency| format!("'{dependency}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let manifest = format!(
            "api_version: qwark/v1\nid: {id}\nname: {id}\nversion: 0.1.0\ndescription: test\nkind: tool\nruntime: remote\npermissions: []\ndependencies: {deps}\n"
        );
        fs::write(package.join("component.yaml"), manifest).unwrap();
        package
    }

    #[test]
    fn installs_package_and_lists_it() {
        let base = temp_dir("install");
        let source = write_package(&base, "base-tool", &[]);
        let manager = ComponentManager::new(base.join("installed"));
        let installed = manager.install(&source).unwrap();
        assert_eq!(installed.manifest.id, "base-tool");
        assert!(manager.list().unwrap().contains_key("base-tool"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn concurrent_installations_of_the_same_component_are_serialized() {
        let base = temp_dir("concurrent-install");
        let source = write_package(&base, "shared-tool", &[]);
        let manager = ComponentManager::new(base.join("installed"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));

        let handles: Vec<_> = (0..2)
            .map(|_| {
                let manager = manager.clone();
                let source = source.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    manager.install(&source).is_ok()
                })
            })
            .collect();

        barrier.wait();
        let successes = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|success| *success)
            .count();

        assert_eq!(successes, 1);
        assert!(manager.list().unwrap().contains_key("shared-tool"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn refuses_missing_dependencies() {
        let base = temp_dir("missing");
        let source = write_package(&base, "addon-tool", &["base-tool"]);
        let manager = ComponentManager::new(base.join("installed"));
        assert!(matches!(
            manager.install(&source),
            Err(ComponentManagerError::MissingDependency { .. })
        ));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn orders_dependencies_before_dependents() {
        let base = temp_dir("order");
        let manager = ComponentManager::new(base.join("installed"));
        let base_package = write_package(&base, "base-tool", &[]);
        manager.install(&base_package).unwrap();
        let addon_package = write_package(&base, "addon-tool", &["base-tool"]);
        manager.install(&addon_package).unwrap();
        assert_eq!(
            manager.installation_order().unwrap(),
            vec!["base-tool".to_owned(), "addon-tool".to_owned()]
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn prevents_uninstalling_a_required_dependency() {
        let base = temp_dir("uninstall");
        let manager = ComponentManager::new(base.join("installed"));
        let base_package = write_package(&base, "base-tool", &[]);
        manager.install(&base_package).unwrap();
        let addon_package = write_package(&base, "addon-tool", &["base-tool"]);
        manager.install(&addon_package).unwrap();
        assert!(matches!(
            manager.uninstall("base-tool"),
            Err(ComponentManagerError::InUse { .. })
        ));
        fs::remove_dir_all(base).unwrap();
    }
}
