use std::{
    fs::OpenOptions,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::Deserialize;

const MAX_CONFIG_SIZE: u64 = 16 * 1024;

/// Persisted executable-path configuration for local runtimes.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub docker_executable: Option<PathBuf>,
    pub podman_executable: Option<PathBuf>,
}

impl RuntimeConfig {
    /// Loads a strict JSON configuration. A missing file means built-in discovery.
    pub fn load(path: &Path) -> Result<Self, io::Error> {
        let mut options = OpenOptions::new();
        options.read(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        }

        #[cfg(windows)]
        {
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Self::default());
                }
                Err(error) => return Err(error),
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "runtime configuration must be a regular, non-symlink file",
                ));
            }
        }

        let file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "runtime configuration must be a regular file",
            ));
        }
        if metadata.len() > MAX_CONFIG_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime configuration exceeds the 16 KiB limit",
            ));
        }

        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_CONFIG_SIZE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CONFIG_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runtime configuration exceeds the 16 KiB limit",
            ));
        }

        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        for (name, executable) in [
            ("docker_executable", config.docker_executable.as_ref()),
            ("podman_executable", config.podman_executable.as_ref()),
        ] {
            if executable.is_some_and(|path| !path.is_absolute()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name} must be an absolute path"),
                ));
            }
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_file(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("sic-runtime-config-{nonce}-{name}.json"))
    }

    #[test]
    fn missing_file_uses_builtin_discovery() {
        let path = temp_file("missing");
        assert_eq!(
            RuntimeConfig::load(&path).unwrap(),
            RuntimeConfig::default()
        );
    }

    #[test]
    fn loads_absolute_executable_overrides() {
        let path = temp_file("valid");
        let docker = std::env::temp_dir().join(if cfg!(windows) {
            "docker.exe"
        } else {
            "docker"
        });
        let podman = std::env::temp_dir().join(if cfg!(windows) {
            "podman.exe"
        } else {
            "podman"
        });
        let contents = serde_json::json!({
            "docker_executable": docker,
            "podman_executable": podman,
        });
        fs::write(&path, serde_json::to_vec(&contents).unwrap()).unwrap();

        let config = RuntimeConfig::load(&path).unwrap();
        assert_eq!(config.docker_executable, Some(docker));
        assert_eq!(config.podman_executable, Some(podman));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_relative_executable_paths_and_unknown_fields() {
        let path = temp_file("invalid");
        fs::write(&path, r#"{"docker_executable":"docker"}"#).unwrap();
        assert!(RuntimeConfig::load(&path).is_err());
        fs::write(&path, r#"{"unexpected":true}"#).unwrap();
        assert!(RuntimeConfig::load(&path).is_err());
        fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_configuration() {
        use std::os::unix::fs::symlink;
        let target = temp_file("target");
        let link = temp_file("link");
        fs::write(&target, "{}").unwrap();
        symlink(&target, &link).unwrap();
        assert!(RuntimeConfig::load(&link).is_err());
        fs::remove_file(link).unwrap();
        fs::remove_file(target).unwrap();
    }
}
