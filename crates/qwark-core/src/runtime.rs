use std::{
    collections::HashMap,
    net::IpAddr,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    io::{self, AsyncReadExt},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

use crate::{manifest::Permission, permission::PermissionSet, resource_manager::ResourceVector};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_COMMAND_OUTPUT: usize = 1024 * 1024;
const MAX_COMMAND_ARGUMENTS: usize = 64;
const MAX_ARGUMENT_LENGTH: usize = 4096;
const MAX_TOTAL_ARGUMENT_LENGTH: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Docker,
    Podman,
    Native,
    VirtualMachine,
    Remote,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeHealth {
    Available,
    Unavailable,
    Degraded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub kind: RuntimeKind,
    pub health: RuntimeHealth,
    pub capabilities: RuntimeCapabilities,
    pub detail: Option<String>,
    /// Stable machine-readable diagnosis for unavailable or degraded runtimes.
    pub diagnostic: Option<String>,
}

/// Features that an adapter can actually enforce, not merely advertise as goals.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RuntimeCapabilities {
    pub container_lifecycle: bool,
    pub resource_limits: bool,
    pub isolated_network: bool,
    pub read_only_rootfs: bool,
}

/// Minimum runtime features required by a workload.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RuntimeRequirements {
    pub container_lifecycle: bool,
    pub resource_limits: bool,
    pub isolated_network: bool,
    pub read_only_rootfs: bool,
}

impl RuntimeCapabilities {
    pub fn satisfies(&self, requirements: RuntimeRequirements) -> bool {
        (!requirements.container_lifecycle || self.container_lifecycle)
            && (!requirements.resource_limits || self.resource_limits)
            && (!requirements.isolated_network || self.isolated_network)
            && (!requirements.read_only_rootfs || self.read_only_rootfs)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerSummary {
    pub id: String,
    pub name: String,
    pub state: String,
    pub status: String,
}

/// A deliberately small container request. Host mounts, published ports,
/// privileged mode, capabilities and network selection are not configurable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerCreateSpec {
    pub name: String,
    /// Must include an immutable sha256 digest, not a mutable tag.
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default = "default_container_resources")]
    pub resources: ResourceVector,
}

fn default_container_resources() -> ResourceVector {
    ResourceVector {
        cpu_millis: 1_000,
        memory_bytes: 512 * 1024 * 1024,
        storage_bytes: 0,
        pids: 128,
        gpu_memory_bytes: 0,
    }
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("runtime is not implemented: {0:?}")]
    NotImplemented(RuntimeKind),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("invalid container identifier")]
    InvalidContainerId,
    #[error("container is not managed by the requesting component")]
    NotOwned,
    #[error("invalid container specification: {0}")]
    InvalidContainerSpec(String),
    #[error("runtime command timed out")]
    Timeout,
    #[error("runtime command output exceeded the configured limit")]
    OutputTooLarge,
    #[error("runtime operation failed: {0}")]
    Operation(String),
}

pub(crate) fn runtime_diagnostic(error: &RuntimeError) -> &'static str {
    match error {
        RuntimeError::Timeout => "probe_timeout",
        RuntimeError::OutputTooLarge => "output_limit_exceeded",
        RuntimeError::PermissionDenied(_) => "executable_permission_denied",
        RuntimeError::Operation(message) => {
            let message = message.to_ascii_lowercase();
            if message.contains("no such file")
                || message.contains("cannot find the file")
                || message.contains("program not found")
                || message.contains("cannot find the file specified")
                || message.contains("system cannot find the file")
            {
                "executable_not_found"
            } else if message.contains("permission denied") || message.contains("access is denied")
            {
                "executable_permission_denied"
            } else if message.contains("cannot connect")
                || message.contains("connection refused")
                || message.contains("daemon")
                || message.contains("machine is not running")
            {
                "daemon_unavailable"
            } else if message.contains("invalid")
                || message.contains("non-utf-8")
                || message.contains("json")
            {
                "invalid_runtime_response"
            } else if message.contains("absolute path") {
                "invalid_executable_configuration"
            } else {
                "runtime_probe_failed"
            }
        }
        _ => "runtime_probe_failed",
    }
}

fn valid_approval_id(id: &str) -> bool {
    id.strip_prefix("ap-").is_some_and(|value| {
        value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

async fn read_bounded<R>(reader: R) -> Result<Vec<u8>, RuntimeError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut output = Vec::new();
    reader
        .take((MAX_COMMAND_OUTPUT + 1) as u64)
        .read_to_end(&mut output)
        .await
        .map_err(|error| {
            RuntimeError::Operation(format!("unable to read runtime output: {error}"))
        })?;
    if output.len() > MAX_COMMAND_OUTPUT {
        return Err(RuntimeError::OutputTooLarge);
    }
    Ok(output)
}

#[async_trait]
#[allow(dead_code)]
pub(crate) trait RuntimeAdapter: Send + Sync {
    fn kind(&self) -> RuntimeKind;
    fn capabilities(&self) -> RuntimeCapabilities;
    async fn health(&self) -> Result<RuntimeInfo, RuntimeError>;
}

#[async_trait]
pub(crate) trait ContainerRuntimeAdapter: RuntimeAdapter {
    async fn list_containers(
        &self,
        component_id: &str,
    ) -> Result<Vec<ContainerSummary>, RuntimeError>;
    /// Find a container created by a specific one-time approval. Adapters
    /// that cannot safely inspect ownership labels must report this as
    /// unsupported rather than guessing.
    async fn find_container_by_approval(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        let _ = (component_id, approval_id);
        Err(RuntimeError::NotImplemented(self.kind()))
    }
    /// Remove only empty, correctly labelled Qwark inference networks.
    /// Unsupported runtimes must not guess at ownership or cleanup.
    async fn cleanup_orphaned_inference_networks(&self) -> Result<usize, RuntimeError> {
        Err(RuntimeError::NotImplemented(self.kind()))
    }
    async fn create_container(
        &self,
        spec: &ContainerCreateSpec,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError>;
    async fn create_inference_container(
        &self,
        profile: &crate::workload::WorkloadProfile,
        model_file: &Path,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError>;
    async fn start_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<Option<String>, RuntimeError>;
    async fn stop_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError>;
    async fn remove_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError>;
}

async fn tunnel_exec_connection(
    client: TcpStream,
    executable: String,
    docker_endpoint: String,
    container_id: String,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut command = Command::new(&executable);
    command_environment(&mut command, &executable);
    command
        .arg(format!("--host={docker_endpoint}"))
        .arg("exec")
        .arg("--interactive")
        .arg("--user=65532:65532")
        .arg(&container_id)
        .arg("/qwark-stdio-proxy")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(container = %container_id, error = %error, "Unable to start inference stdio tunnel");
            return;
        }
    };
    let Some(mut child_stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        return;
    };
    let Some(mut child_stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        return;
    };
    let (mut client_read, mut client_write) = client.into_split();
    let mut input = tokio::spawn(async move { io::copy(&mut client_read, &mut child_stdin).await });
    let mut output =
        tokio::spawn(async move { io::copy(&mut child_stdout, &mut client_write).await });

    tokio::select! {
        _ = shutdown.changed() => {
            let _ = child.kill().await;
            input.abort();
            output.abort();
        }
        _ = &mut input => {
            // The local client disconnected; terminate its dedicated exec tunnel.
            let _ = child.kill().await;
            output.abort();
        }
        _ = &mut output => {
            input.abort();
            let _ = child.wait().await;
        }
    }
}

/// Preserve only the user's Docker configuration location and the
/// platform variables needed to launch the CLI. DOCKER_HOST and
/// DOCKER_CONTEXT are deliberately not inherited.
fn command_environment(command: &mut Command, executable: &str) {
    command.env_clear();
    for key in [
        "HOME",
        "USERPROFILE",
        "DOCKER_CONFIG",
        "XDG_CONFIG_HOME",
        "XDG_RUNTIME_DIR",
        "TMPDIR",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    #[cfg(windows)]
    for key in [
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMDATA",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }

    // Do not inherit an arbitrary PATH, but retain standard helper locations
    // and the selected runtime's own directory.
    let mut search_paths = Vec::new();
    if let Some(parent) = Path::new(executable).parent() {
        search_paths.push(parent.to_path_buf());
    }
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SYSTEMROOT") {
        search_paths.push(std::path::PathBuf::from(root).join("System32"));
    }
    #[cfg(target_os = "macos")]
    search_paths.extend([
        std::path::PathBuf::from("/opt/homebrew/bin"),
        std::path::PathBuf::from("/usr/local/bin"),
        std::path::PathBuf::from("/usr/bin"),
        std::path::PathBuf::from("/bin"),
        std::path::PathBuf::from("/usr/sbin"),
        std::path::PathBuf::from("/sbin"),
    ]);
    #[cfg(all(unix, not(target_os = "macos")))]
    search_paths.extend([
        std::path::PathBuf::from("/usr/local/sbin"),
        std::path::PathBuf::from("/usr/local/bin"),
        std::path::PathBuf::from("/usr/sbin"),
        std::path::PathBuf::from("/usr/bin"),
        std::path::PathBuf::from("/sbin"),
        std::path::PathBuf::from("/bin"),
    ]);
    if let Ok(path) = std::env::join_paths(search_paths) {
        command.env("PATH", path);
    }
}

fn validate_local_docker_endpoint(endpoint: &str) -> Result<(), RuntimeError> {
    let is_local = if let Some(path) = endpoint.strip_prefix("unix://") {
        #[cfg(unix)]
        {
            std::path::Path::new(path).is_absolute()
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    } else if let Some(pipe) = endpoint.strip_prefix("npipe:////./pipe/") {
        #[cfg(windows)]
        {
            !pipe.is_empty() && !pipe.contains('/') && !pipe.contains('\\')
        }
        #[cfg(not(windows))]
        {
            let _ = pipe;
            false
        }
    } else if let Some(authority) = endpoint.strip_prefix("tcp://") {
        if authority.contains('/') || authority.contains('@') || authority.contains('?') {
            false
        } else {
            let host = if authority.starts_with('[') {
                authority
                    .split_once(']')
                    .and_then(|(host, remainder)| remainder.starts_with(':').then(|| &host[1..]))
            } else {
                authority.rsplit_once(':').map(|(host, _)| host)
            };
            host.is_some_and(|host| {
                host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
            })
        }
    } else {
        false
    };

    if is_local {
        Ok(())
    } else {
        Err(RuntimeError::Operation(
            "Docker default context must use a local Unix socket, Windows named pipe, or loopback TCP endpoint; remote contexts are disabled".into(),
        ))
    }
}

#[derive(Debug)]
struct InferenceProxyHandle {
    endpoint: String,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

#[derive(Debug)]
enum InferenceContainerTransport {
    ExecStdio,
    LegacyNetwork {
        approval_id: String,
        network_name: String,
    },
}

/// Docker CLI adapter. It never invokes a shell and accepts only validated
/// container IDs for lifecycle operations. New containers receive a fixed,
/// restrictive security profile; callers cannot override it.
#[derive(Debug, Clone)]
pub struct DockerRuntime {
    executable: String,
    inference_proxies: Arc<Mutex<HashMap<String, InferenceProxyHandle>>>,
}

impl Default for DockerRuntime {
    fn default() -> Self {
        #[cfg(windows)]
        let candidates = [r"C:\Program Files\Docker\Docker\resources\bin\docker.exe"];
        #[cfg(target_os = "macos")]
        let candidates = ["/opt/homebrew/bin/docker", "/usr/local/bin/docker"];
        #[cfg(all(unix, not(target_os = "macos")))]
        let candidates = ["/usr/bin/docker", "/usr/local/bin/docker"];
        let executable = candidates
            .iter()
            .find(|path| std::path::Path::new(path).is_file())
            .copied()
            .unwrap_or(candidates[0]);
        Self::new(executable)
    }
}

impl DockerRuntime {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            inference_proxies: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn start_exec_proxy(&self, container_id: &str) -> Result<String, RuntimeError> {
        Self::validate_container_id(container_id)?;
        {
            let mut proxies = self.inference_proxies.lock().map_err(|_| {
                RuntimeError::Operation("inference proxy registry lock is poisoned".into())
            })?;
            if let Some(proxy) = proxies.get(container_id)
                && !proxy.task.is_finished()
            {
                return Ok(proxy.endpoint.clone());
            }
            proxies.remove(container_id);
        }

        let docker_endpoint = self.resolve_local_endpoint().await?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|error| {
            RuntimeError::Operation(format!("unable to bind local inference proxy: {error}"))
        })?;
        let local_address = listener.local_addr().map_err(|error| {
            RuntimeError::Operation(format!("unable to inspect local inference proxy: {error}"))
        })?;
        let endpoint = format!("http://127.0.0.1:{}", local_address.port());
        let executable = self.executable.clone();
        let container_id = container_id.to_owned();
        let task_container_id = container_id.clone();
        let connection_slots = Arc::new(tokio::sync::Semaphore::new(8));
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let connection_shutdown_tx = shutdown.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((client, _)) => {
                                let Ok(permit) = connection_slots.clone().try_acquire_owned() else {
                                    drop(client);
                                    continue;
                                };
                                let executable = executable.clone();
                                let docker_endpoint = docker_endpoint.clone();
                                let container_id = task_container_id.clone();
                                let connection_shutdown = connection_shutdown_tx.subscribe();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    tunnel_exec_connection(
                                        client,
                                        executable,
                                        docker_endpoint,
                                        container_id,
                                        connection_shutdown,
                                    )
                                    .await;
                                });
                            }
                            Err(error) => {
                                tracing::warn!(error = %error, "Local inference proxy accept failed");
                                break;
                            }
                        }
                    }
                }
            }
        });

        let mut proxies = self.inference_proxies.lock().map_err(|_| {
            let _ = shutdown.send(true);
            task.abort();
            RuntimeError::Operation("inference proxy registry lock is poisoned".into())
        })?;
        if let Some(existing) = proxies.get(&container_id)
            && !existing.task.is_finished()
        {
            let existing_endpoint = existing.endpoint.clone();
            let _ = shutdown.send(true);
            task.abort();
            return Ok(existing_endpoint);
        }
        proxies.insert(
            container_id,
            InferenceProxyHandle {
                endpoint: endpoint.clone(),
                shutdown,
                task,
            },
        );
        Ok(endpoint)
    }

    async fn stop_exec_proxy(&self, container_id: &str) -> Result<(), RuntimeError> {
        let proxy = self
            .inference_proxies
            .lock()
            .map_err(|_| {
                RuntimeError::Operation("inference proxy registry lock is poisoned".into())
            })?
            .remove(container_id);
        if let Some(proxy) = proxy {
            let _ = proxy.shutdown.send(true);
            proxy.task.abort();
            let _ = timeout(Duration::from_secs(2), proxy.task).await;
        }
        Ok(())
    }

    async fn remove_inference_network(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<(), RuntimeError> {
        let name = crate::inference_network::network_name(approval_id)
            .map_err(|error| RuntimeError::InvalidContainerSpec(error.to_string()))?;
        let inspect = self
            .run(&["network".into(), "inspect".into(), name.clone()])
            .await?;
        crate::inference_network::validate_network_inspect_json(
            &inspect,
            &name,
            component_id,
            approval_id,
        )
        .map_err(|error| RuntimeError::InvalidContainerSpec(error.to_string()))?;
        let documents: Vec<serde_json::Value> =
            serde_json::from_str(&inspect).map_err(|error| {
                RuntimeError::Operation(format!(
                    "Docker network inspect returned invalid JSON: {error}"
                ))
            })?;
        let attached = documents[0]
            .get("Containers")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|containers| !containers.is_empty());
        if attached {
            return Err(RuntimeError::Operation(
                "refusing to remove an inference network that still has attached containers".into(),
            ));
        }
        self.run(&["network".into(), "rm".into(), name]).await?;
        Ok(())
    }

    async fn verify_inference_network(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        let name = crate::inference_network::network_name(approval_id)
            .map_err(|error| RuntimeError::InvalidContainerSpec(error.to_string()))?;
        let inspect = self
            .run(&["network".into(), "inspect".into(), name.clone()])
            .await?;
        crate::inference_network::validate_network_inspect_json(
            &inspect,
            &name,
            component_id,
            approval_id,
        )
        .map_err(|error| RuntimeError::InvalidContainerSpec(error.to_string()))?;
        Ok(name)
    }

    async fn run(&self, args: &[String]) -> Result<String, RuntimeError> {
        let endpoint = self.resolve_local_endpoint().await?;
        self.run_cli(args, Some(&endpoint)).await
    }

    /// Resolve the explicitly named default context, then pin every operation
    /// to its inspected endpoint. Remote SSH/TCP contexts are rejected.
    async fn resolve_local_endpoint(&self) -> Result<String, RuntimeError> {
        let output = self
            .run_cli(
                &[
                    "context".into(),
                    "inspect".into(),
                    "default".into(),
                    "--format".into(),
                    "{{json .Endpoints.docker.Host}}".into(),
                ],
                None,
            )
            .await?;
        let endpoint: String = serde_json::from_str(output.trim()).map_err(|error| {
            RuntimeError::Operation(format!(
                "Docker default context returned an invalid endpoint: {error}"
            ))
        })?;
        validate_local_docker_endpoint(&endpoint)?;
        Ok(endpoint)
    }

    async fn run_cli(
        &self,
        args: &[String],
        endpoint: Option<&str>,
    ) -> Result<String, RuntimeError> {
        if !std::path::Path::new(&self.executable).is_absolute() {
            return Err(RuntimeError::Operation(
                "Docker executable must be configured with an absolute path".into(),
            ));
        }
        let mut command = Command::new(&self.executable);
        command_environment(&mut command, &self.executable);
        command.stdin(Stdio::null());
        if let Some(endpoint) = endpoint {
            command.arg(format!("--host={endpoint}"));
        }
        let mut child = command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                RuntimeError::Operation(format!("unable to launch Docker CLI: {error}"))
            })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RuntimeError::Operation("Docker stdout pipe was not available".into())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            RuntimeError::Operation("Docker stderr pipe was not available".into())
        })?;

        let (stdout, stderr, status) = timeout(COMMAND_TIMEOUT, async {
            let stdout = read_bounded(stdout);
            let stderr = read_bounded(stderr);
            let status = async {
                child.wait().await.map_err(|error| {
                    RuntimeError::Operation(format!("unable to wait for Docker CLI: {error}"))
                })
            };
            tokio::try_join!(stdout, stderr, status)
        })
        .await
        .map_err(|_| RuntimeError::Timeout)??;

        if !status.success() {
            return Err(RuntimeError::Operation(format!(
                "Docker command failed ({status}): {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }

        String::from_utf8(stdout).map_err(|error| {
            RuntimeError::Operation(format!("Docker returned non-UTF-8 output: {error}"))
        })
    }

    pub(crate) async fn list_containers(
        &self,
        component_id: &str,
    ) -> Result<Vec<ContainerSummary>, RuntimeError> {
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        let output = self
            .run(&[
                "ps".into(),
                "-a".into(),
                "--filter".into(),
                "label=qwark.managed=true".into(),
                "--filter".into(),
                format!("label=qwark.component={component_id}"),
                "--no-trunc".into(),
                "--format".into(),
                "{{.ID}}\t{{.Names}}\t{{.State}}\t{{.Status}}".into(),
            ])
            .await?;

        output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let fields: Vec<&str> = line.splitn(4, '\t').collect();
                if fields.len() != 4 {
                    return Err(RuntimeError::Operation(
                        "unexpected Docker container listing format".into(),
                    ));
                }
                Ok(ContainerSummary {
                    id: fields[0].to_owned(),
                    name: fields[1].to_owned(),
                    state: fields[2].to_owned(),
                    status: fields[3].to_owned(),
                })
            })
            .collect()
    }

    /// Find a container created by a specific one-time approval label.
    /// The lookup is read-only and refuses ambiguous matches.
    pub(crate) async fn find_container_by_approval(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        if !crate::manifest::valid_id(component_id) || !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component or approval ID".into(),
            ));
        }
        for attempt in 0..20 {
            let output = self
                .run(&[
                    "ps".into(),
                    "-aq".into(),
                    "--no-trunc".into(),
                    "--filter".into(),
                    "label=qwark.managed=true".into(),
                    "--filter".into(),
                    format!("label=qwark.component={component_id}"),
                    "--filter".into(),
                    format!("label=qwark.approval={approval_id}"),
                ])
                .await?;
            let mut ids = output.lines().map(str::trim).filter(|id| !id.is_empty());
            if let Some(id) = ids.next() {
                Self::validate_container_id(id)?;
                if ids.next().is_some() {
                    return Err(RuntimeError::Operation(
                        "multiple containers match the same Qwark approval; refusing automatic recovery"
                            .into(),
                    ));
                }
                return Ok(Some(id.to_owned()));
            }
            if attempt < 19 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        Ok(None)
    }

    /// Remove empty Qwark inference networks left behind by interrupted
    /// creates. Every candidate is re-inspected and validated before removal;
    /// Docker itself remains the final authority if a container attaches in
    /// the interval between inspection and removal.
    pub(crate) async fn cleanup_orphaned_inference_networks(&self) -> Result<usize, RuntimeError> {
        let output = self
            .run(&[
                "network".into(),
                "ls".into(),
                "-q".into(),
                "--no-trunc".into(),
                "--filter".into(),
                "label=qwark.managed=true".into(),
                "--filter".into(),
                "label=qwark.workload=inference".into(),
            ])
            .await?;
        let mut removed = 0usize;

        for network_id in output.lines().map(str::trim).filter(|id| !id.is_empty()) {
            if let Err(error) = Self::validate_container_id(network_id) {
                tracing::warn!(network = %network_id, error = %error, "Skipping malformed Docker network ID during orphan cleanup");
                continue;
            }

            let inspect = match self
                .run(&["network".into(), "inspect".into(), network_id.into()])
                .await
            {
                Ok(inspect) => inspect,
                Err(error) => {
                    tracing::warn!(network = %network_id, error = %error, "Could not inspect candidate inference network; leaving it untouched");
                    continue;
                }
            };
            let documents = match serde_json::from_str::<Vec<serde_json::Value>>(&inspect) {
                Ok(documents) if documents.len() == 1 => documents,
                Ok(_) => {
                    tracing::warn!(network = %network_id, "Unexpected Docker network inspect result; leaving network untouched");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(network = %network_id, error = %error, "Invalid Docker network inspect JSON; leaving network untouched");
                    continue;
                }
            };
            let network = &documents[0];
            let labels = network.get("Labels");
            let component_id = labels
                .and_then(|value| value.get("qwark.component"))
                .and_then(serde_json::Value::as_str);
            let approval_id = labels
                .and_then(|value| value.get("qwark.approval"))
                .and_then(serde_json::Value::as_str);
            let (Some(component_id), Some(approval_id)) = (component_id, approval_id) else {
                tracing::warn!(network = %network_id, "Inference network is missing ownership labels; leaving it untouched");
                continue;
            };
            let expected_name = match crate::inference_network::network_name(approval_id) {
                Ok(name) => name,
                Err(error) => {
                    tracing::warn!(network = %network_id, error = %error, "Inference network has an invalid approval label; leaving it untouched");
                    continue;
                }
            };
            if network.get("Name").and_then(serde_json::Value::as_str)
                != Some(expected_name.as_str())
            {
                tracing::warn!(network = %network_id, "Inference network name does not match its approval label; leaving it untouched");
                continue;
            }
            let orphaned = match crate::inference_network::is_orphaned_network_inspect_json(
                &inspect,
                &expected_name,
                component_id,
                approval_id,
            ) {
                Ok(orphaned) => orphaned,
                Err(error) => {
                    tracing::warn!(network = %network_id, error = %error, "Inference network failed ownership or attachment validation; leaving it untouched");
                    continue;
                }
            };
            if !orphaned {
                continue;
            }
            match self
                .run(&["network".into(), "rm".into(), network_id.into()])
                .await
            {
                Ok(_) => removed += 1,
                Err(error) => {
                    tracing::warn!(network = %network_id, error = %error, "Could not remove orphaned inference network; Docker may have observed a concurrent attachment");
                }
            }
        }
        Ok(removed)
    }

    pub(crate) async fn create_container(
        &self,
        spec: &ContainerCreateSpec,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        Self::require_container_permission(permissions)?;
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        if !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid approval ID".into(),
            ));
        }
        let args = Self::build_create_args(spec, component_id, approval_id)?;
        let output = match self.run(&args).await {
            Ok(output) => output,
            Err(RuntimeError::Timeout) => {
                // The Docker daemon may have completed creation after the CLI was killed.
                // A unique approval label makes the result safely discoverable.
                let mut recovered = None;
                for _ in 0..20 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let query = tokio::time::timeout(
                        Duration::from_millis(250),
                        self.run(&[
                            "ps".into(),
                            "-aq".into(),
                            "--no-trunc".into(),
                            "--filter".into(),
                            format!("label=qwark.approval={approval_id}"),
                        ]),
                    )
                    .await;
                    if let Ok(Ok(output)) = query {
                        let candidate = output.trim();
                        if !candidate.is_empty() && Self::validate_container_id(candidate).is_ok() {
                            recovered = Some(candidate.to_owned());
                            break;
                        }
                    }
                }
                if let Some(id) = recovered {
                    return Ok(id);
                }
                return Err(RuntimeError::Timeout);
            }
            Err(error) => return Err(error),
        };
        let id = output.trim();
        Self::validate_container_id(id)?;
        Ok(id.to_owned())
    }

    pub fn validate_create_spec(
        spec: &ContainerCreateSpec,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        Self::build_create_args(spec, component_id, "ap-0123456789abcdef0123456789abcdef")
            .map(|_| ())
    }

    fn build_create_args(
        spec: &ContainerCreateSpec,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Vec<String>, RuntimeError> {
        Self::validate_container_name(&spec.name)?;
        Self::validate_image_digest(&spec.image)?;
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        if !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid approval ID".into(),
            ));
        }
        Self::validate_command(&spec.command)?;

        if !spec.resources.is_valid_request() {
            return Err(RuntimeError::InvalidContainerSpec(
                "CPU, memory and PID limits must be non-zero".into(),
            ));
        }
        if spec.resources.gpu_memory_bytes > 0 {
            return Err(RuntimeError::InvalidContainerSpec(
                "this Docker adapter does not support GPU memory limits".into(),
            ));
        }
        let cpu_limit = format!("{:.3}", spec.resources.cpu_millis as f64 / 1_000.0);
        let mut args = vec![
            "create".into(),
            "--pull=never".into(),
            format!("--name={}", spec.name),
            "--label=qwark.managed=true".into(),
            format!("--label=qwark.component={component_id}"),
            format!("--label=qwark.approval={approval_id}"),
            "--network=none".into(),
            "--read-only".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges:true".into(),
            format!("--pids-limit={}", spec.resources.pids),
            format!("--memory={}", spec.resources.memory_bytes),
            format!("--memory-swap={}", spec.resources.memory_bytes),
            format!("--cpus={cpu_limit}"),
            "--ulimit=nofile=1024:1024".into(),
            "--user=65532:65532".into(),
            "--init".into(),
            "--restart=no".into(),
            "--log-driver=json-file".into(),
            "--log-opt=max-size=10m".into(),
            "--log-opt=max-file=3".into(),
            "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=64m".into(),
            "--".into(),
            spec.image.clone(),
        ];
        args.extend(spec.command.iter().cloned());
        Ok(args)
    }

    /// Translate a validated inference profile into a restrictive Docker
    /// create command. The source path must have been resolved by Core from
    /// the profile's logical ModelArtifacts ID; it is never accepted from UI
    /// or model-generated input.
    ///
    /// The workload has no network interface. Core reaches its loopback-only
    /// inference server through a fixed Docker exec stdio tunnel.
    /// Memory workloads are intentionally rejected until encrypted-vault
    /// storage and key brokering are implemented.
    pub(crate) fn build_inference_workload_args(
        profile: &crate::workload::WorkloadProfile,
        model_file: &Path,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Vec<String>, RuntimeError> {
        profile.validate().map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!("invalid workload profile: {error}"))
        })?;
        if profile.kind != crate::workload::WorkloadKind::Inference {
            return Err(RuntimeError::InvalidContainerSpec(
                "only inference workloads can be created by this adapter path".into(),
            ));
        }
        if !crate::manifest::valid_id(component_id) || !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component or approval identifier".into(),
            ));
        }
        Self::validate_image_digest(&profile.image)?;

        let model_mount = profile
            .mounts
            .iter()
            .find(|mount| mount.source == crate::workload::DataSource::ModelArtifacts)
            .ok_or_else(|| {
                RuntimeError::InvalidContainerSpec("model artifact mount is missing".into())
            })?;
        if model_mount.source_id != "managed-models"
            || model_mount.access != crate::workload::MountAccess::ReadOnly
            || model_mount.container_target != "/model.gguf"
        {
            return Err(RuntimeError::InvalidContainerSpec(
                "inference model mount must be read-only at /model.gguf".into(),
            ));
        }

        let metadata = std::fs::symlink_metadata(model_file).map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!(
                "unable to inspect Core-resolved model file: {error}"
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(RuntimeError::InvalidContainerSpec(
                "model mount source must be a regular file, not a symlink".into(),
            ));
        }
        let canonical = std::fs::canonicalize(model_file).map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!(
                "unable to canonicalize model file source: {error}"
            ))
        })?;
        if canonical != model_file {
            return Err(RuntimeError::InvalidContainerSpec(
                "model file source must already be canonical".into(),
            ));
        }
        #[cfg(windows)]
        let docker_path = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
        #[cfg(not(windows))]
        let docker_path = canonical.as_path();
        let source = docker_path.to_str().ok_or_else(|| {
            RuntimeError::InvalidContainerSpec(
                "model file source contains non-UTF-8 path data".into(),
            )
        })?;
        if source.contains(',') || source.contains('\n') || source.contains('\r') {
            return Err(RuntimeError::InvalidContainerSpec(
                "model file source contains characters unsupported by Docker mount syntax".into(),
            ));
        }

        let cpu_limit = format!("{:.3}", profile.cpu_millis as f64 / 1_000.0);
        let args = vec![
            "create".into(),
            "--pull=never".into(),
            format!("--name=qwark-inference-{approval_id}"),
            "--label=qwark.managed=true".into(),
            format!("--label=qwark.component={component_id}"),
            format!("--label=qwark.approval={approval_id}"),
            "--label=qwark.workload=inference".into(),
            format!("--label=qwark.source={}", model_mount.source_id),
            "--label=qwark.transport=exec-stdio".into(),
            "--network=none".into(),
            "--read-only".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges:true".into(),
            format!("--pids-limit={}", profile.pids_limit),
            format!("--memory={}", profile.memory_bytes),
            format!("--memory-swap={}", profile.memory_bytes),
            format!("--cpus={cpu_limit}"),
            "--ulimit=nofile=1024:1024".into(),
            "--user=65532:65532".into(),
            "--init".into(),
            "--restart=no".into(),
            "--log-driver=json-file".into(),
            "--log-opt=max-size=10m".into(),
            "--log-opt=max-file=3".into(),
            "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=64m".into(),
            "--env=QWARK_MODEL_PATH=/model.gguf".into(),
            format!("--mount=type=bind,source={source},target=/model.gguf,readonly"),
            "--".into(),
            profile.image.clone(),
        ];
        // This profile deliberately has no caller-controlled command field.
        // The image's pinned entrypoint is the only executable contract.
        Ok(args)
    }

    /// Create a stopped Inference container and verify its effective
    /// configuration before returning its ID to the controller. It never
    /// starts the workload; starting remains a separate approved operation.
    #[allow(dead_code)]
    pub(crate) async fn create_inference_container(
        &self,
        profile: &crate::workload::WorkloadProfile,
        model_file: &Path,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        Self::require_container_permission(permissions)?;
        if !crate::manifest::valid_id(component_id) || !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component or approval identifier".into(),
            ));
        }
        let args =
            Self::build_inference_workload_args(profile, model_file, component_id, approval_id)?;
        let create_result = match self.run(&args).await {
            Ok(output) => {
                let id = output.trim();
                Self::validate_container_id(id).map(|()| id.to_owned())
            }
            Err(RuntimeError::Timeout) => {
                // A daemon may have completed create after the CLI timeout.
                // Recover only the unique container bearing this one-time ticket.
                match self
                    .run(&[
                        "ps".into(),
                        "-aq".into(),
                        "--no-trunc".into(),
                        "--filter".into(),
                        format!("label=qwark.approval={approval_id}"),
                    ])
                    .await
                {
                    Ok(output) => {
                        let ids: Vec<_> = output
                            .lines()
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .collect();
                        if ids.len() == 1 {
                            Self::validate_container_id(ids[0]).map(|()| ids[0].to_owned())
                        } else {
                            Err(RuntimeError::Operation(
                                "timed-out inference creation could not be recovered uniquely"
                                    .into(),
                            ))
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        let id = match create_result {
            Ok(id) => id,
            Err(error) => {
                return Err(error);
            }
        };

        let inspect = self
            .run(&["inspect".into(), "--type=container".into(), id.clone()])
            .await;
        let verification = match inspect {
            Ok(output) => Self::validate_inference_inspect(
                &output,
                profile,
                model_file,
                component_id,
                approval_id,
            ),
            Err(error) => Err(error),
        };
        if let Err(error) = verification {
            // The container is still stopped. Remove it only through the
            // existing ownership-checked path; never force-remove it.
            if let Err(cleanup_error) = self.remove_container(&id, permissions, component_id).await
            {
                tracing::error!(
                    component = %component_id,
                    container = %id,
                    error = %cleanup_error,
                    "Rejected inference container could not be cleaned up"
                );
            }
            return Err(error);
        }
        Ok(id)
    }

    /// Validate Docker's effective configuration after creation. This is
    /// deliberately separate from argument generation so a future lifecycle
    /// path can fail closed if the daemon normalizes or ignores a setting.
    fn validate_inference_inspect(
        output: &str,
        profile: &crate::workload::WorkloadProfile,
        model_file: &Path,
        component_id: &str,
        approval_id: &str,
    ) -> Result<(), RuntimeError> {
        profile.validate().map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!("invalid workload profile: {error}"))
        })?;
        let documents: Vec<serde_json::Value> = serde_json::from_str(output).map_err(|error| {
            RuntimeError::Operation(format!("Docker inspect returned invalid JSON: {error}"))
        })?;
        if documents.len() != 1 {
            return Err(RuntimeError::InvalidContainerSpec(
                "Docker inspect must return exactly one container".into(),
            ));
        }
        let container = &documents[0];
        let host = container.get("HostConfig").ok_or_else(|| {
            RuntimeError::InvalidContainerSpec("Docker inspect omitted HostConfig".into())
        })?;
        let config = container.get("Config").ok_or_else(|| {
            RuntimeError::InvalidContainerSpec("Docker inspect omitted Config".into())
        })?;
        let labels = config.get("Labels");
        let label_matches = |key: &str, expected: &str| {
            labels
                .and_then(|value| value.get(key))
                .and_then(serde_json::Value::as_str)
                == Some(expected)
        };
        let number_matches = |key: &str, expected: u64| {
            host.get(key).and_then(serde_json::Value::as_u64) == Some(expected)
        };
        let array_contains = |key: &str, expected: &str| {
            host.get(key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(expected)))
        };
        let mount_source = std::fs::canonicalize(model_file).map_err(|error| {
            RuntimeError::InvalidContainerSpec(format!(
                "unable to revalidate model file source: {error}"
            ))
        })?;
        let mount_source = mount_source.to_str().ok_or_else(|| {
            RuntimeError::InvalidContainerSpec("model file source is not valid UTF-8".into())
        })?;
        let mount_matches = container
            .get("Mounts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|mounts| {
                let mut model_mount_count = 0;
                let only_expected_mounts = mounts.iter().all(|mount| {
                    let mount_type = mount.get("Type").and_then(serde_json::Value::as_str);
                    let destination = mount.get("Destination").and_then(serde_json::Value::as_str);
                    if mount_type == Some("bind") && destination == Some("/model.gguf") {
                        model_mount_count += 1;
                        mount.get("Source").and_then(serde_json::Value::as_str)
                            == Some(mount_source)
                            && mount.get("RW").and_then(serde_json::Value::as_bool) == Some(false)
                    } else {
                        mount_type == Some("tmpfs")
                            && destination == Some("/tmp")
                            && mount.get("RW").and_then(serde_json::Value::as_bool) == Some(true)
                    }
                });
                only_expected_mounts && model_mount_count == 1
            });
        let expected_nano_cpus = u64::from(profile.cpu_millis) * 1_000_000;
        let expected_memory_swap = profile.memory_bytes;
        let no_published_ports = host.get("PortBindings").is_none_or(|bindings| {
            bindings.is_null()
                || bindings
                    .as_object()
                    .is_some_and(|bindings| bindings.is_empty())
        });
        let no_network_interfaces = host.get("NetworkMode").and_then(serde_json::Value::as_str)
            == Some("none")
            && container
                .pointer("/NetworkSettings/Networks")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|networks| networks.len() == 1 && networks.contains_key("none"));
        // Docker inspect exposes the effective tmpfs options separately from
        // Mounts. Verify every restriction instead of treating any writable
        // /tmp mount as equivalent to the approved bounded no-exec tmpfs.
        let tmpfs_valid = host
            .get("Tmpfs")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|tmpfs| {
                tmpfs.len() == 1
                    && tmpfs
                        .get("/tmp")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|options| {
                            let options: Vec<_> = options.split(',').collect();
                            options.len() == 5
                                && options.contains(&"rw")
                                && options.contains(&"noexec")
                                && options.contains(&"nosuid")
                                && options.contains(&"nodev")
                                && options.contains(&"size=64m")
                        })
            });
        let nofile_limit_valid = host
            .get("Ulimits")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|limits| {
                limits.len() == 1
                    && limits[0].get("Name").and_then(serde_json::Value::as_str) == Some("nofile")
                    && limits[0].get("Soft").and_then(serde_json::Value::as_i64) == Some(1024)
                    && limits[0].get("Hard").and_then(serde_json::Value::as_i64) == Some(1024)
            });
        let restart_policy_valid = host.get("RestartPolicy").is_some_and(|policy| {
            policy.get("Name").and_then(serde_json::Value::as_str) == Some("no")
                && policy
                    .get("MaximumRetryCount")
                    .and_then(serde_json::Value::as_u64)
                    == Some(0)
        });
        let log_config_valid = host.get("LogConfig").is_some_and(|config| {
            let options = config.get("Config").and_then(serde_json::Value::as_object);
            config.get("Type").and_then(serde_json::Value::as_str) == Some("json-file")
                && options.is_some_and(|options| {
                    options.len() == 2
                        && options.get("max-size").and_then(serde_json::Value::as_str)
                            == Some("10m")
                        && options.get("max-file").and_then(serde_json::Value::as_str) == Some("3")
                })
        });
        let model_path_env_valid = config
            .get("Env")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|environment| {
                environment
                    .iter()
                    .any(|entry| entry.as_str() == Some("QWARK_MODEL_PATH=/model.gguf"))
            });

        let valid = profile.kind == crate::workload::WorkloadKind::Inference
            && label_matches("qwark.managed", "true")
            && label_matches("qwark.component", component_id)
            && label_matches("qwark.approval", approval_id)
            && label_matches("qwark.workload", "inference")
            && label_matches("qwark.source", profile.mounts[0].source_id.as_str())
            && label_matches("qwark.transport", "exec-stdio")
            && config.get("Image").and_then(serde_json::Value::as_str)
                == Some(profile.image.as_str())
            && host
                .get("ReadonlyRootfs")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            && host.get("Privileged").and_then(serde_json::Value::as_bool) == Some(false)
            && host.get("CapAdd").is_none_or(serde_json::Value::is_null)
            && array_contains("CapDrop", "ALL")
            && array_contains("SecurityOpt", "no-new-privileges:true")
            && number_matches("PidsLimit", u64::from(profile.pids_limit))
            && number_matches("Memory", profile.memory_bytes)
            && number_matches("MemorySwap", expected_memory_swap)
            && number_matches("NanoCpus", expected_nano_cpus)
            && config.get("User").and_then(serde_json::Value::as_str) == Some("65532:65532")
            && no_published_ports
            && no_network_interfaces
            && tmpfs_valid
            && nofile_limit_valid
            && restart_policy_valid
            && log_config_valid
            && model_path_env_valid
            && mount_matches;

        if valid {
            Ok(())
        } else {
            Err(RuntimeError::InvalidContainerSpec(
                "created inference container does not match the approved security profile".into(),
            ))
        }
    }

    fn validate_container_name(name: &str) -> Result<(), RuntimeError> {
        let valid = !name.is_empty()
            && name.len() <= 63
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        if valid {
            Ok(())
        } else {
            Err(RuntimeError::InvalidContainerSpec(
                "container name must be 1-63 characters and use only letters, digits, '.', '_' or '-'".into(),
            ))
        }
    }

    fn validate_image_digest(image: &str) -> Result<(), RuntimeError> {
        let Some((repository, digest)) = image.rsplit_once("@sha256:") else {
            return Err(RuntimeError::InvalidContainerSpec(
                "image must be pinned with an @sha256 digest".into(),
            ));
        };
        let valid_repository = !repository.is_empty()
            && repository.as_bytes()[0].is_ascii_alphanumeric()
            && repository.len() <= 255
            && repository.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._/-:".contains(&byte)
            });
        let valid_digest =
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
        if valid_repository && valid_digest {
            Ok(())
        } else {
            Err(RuntimeError::InvalidContainerSpec(
                "image reference must contain a valid repository and 64-character sha256 digest"
                    .into(),
            ))
        }
    }

    fn validate_command(command: &[String]) -> Result<(), RuntimeError> {
        let total_length: usize = command.iter().map(String::len).sum();
        if command.len() > MAX_COMMAND_ARGUMENTS
            || total_length > MAX_TOTAL_ARGUMENT_LENGTH
            || command
                .iter()
                .any(|argument| argument.len() > MAX_ARGUMENT_LENGTH || argument.contains('\0'))
        {
            return Err(RuntimeError::InvalidContainerSpec(
                "command exceeds the argument count, length or character limits".into(),
            ));
        }
        Ok(())
    }

    async fn verify_owner(&self, id: &str, component_id: &str) -> Result<(), RuntimeError> {
        Self::validate_container_id(id)?;
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        let template = r#"{{ index .Config.Labels "qwark.managed" }}|{{ index .Config.Labels "qwark.component" }}"#;
        let output = self
            .run(&[
                "inspect".into(),
                "--format".into(),
                template.into(),
                id.into(),
            ])
            .await?;
        if output.trim() != format!("true|{component_id}") {
            return Err(RuntimeError::NotOwned);
        }
        Ok(())
    }

    async fn inference_container_transport(
        &self,
        id: &str,
    ) -> Result<Option<InferenceContainerTransport>, RuntimeError> {
        let output = self
            .run(&["inspect".into(), "--type=container".into(), id.into()])
            .await?;
        let documents: Vec<serde_json::Value> = serde_json::from_str(&output).map_err(|error| {
            RuntimeError::Operation(format!(
                "Docker container inspect returned invalid JSON: {error}"
            ))
        })?;
        if documents.len() != 1 {
            return Err(RuntimeError::Operation(
                "Docker inspect must return exactly one container".into(),
            ));
        }
        let container = &documents[0];
        let labels = container.pointer("/Config/Labels");
        let workload = labels
            .and_then(|value| value.get("qwark.workload"))
            .and_then(serde_json::Value::as_str);
        if workload != Some("inference") {
            return Ok(None);
        }
        let approval_id = labels
            .and_then(|value| value.get("qwark.approval"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                RuntimeError::InvalidContainerSpec(
                    "inference container is missing its approval label".into(),
                )
            })?;

        let transport = labels
            .and_then(|value| value.get("qwark.transport"))
            .and_then(serde_json::Value::as_str);
        if transport == Some("exec-stdio") {
            let host = container.get("HostConfig").ok_or_else(|| {
                RuntimeError::InvalidContainerSpec(
                    "inference container is missing HostConfig".into(),
                )
            })?;
            let no_published_ports = host.get("PortBindings").is_none_or(|bindings| {
                bindings.is_null()
                    || bindings
                        .as_object()
                        .is_some_and(|bindings| bindings.is_empty())
            });
            let no_network = host.get("NetworkMode").and_then(serde_json::Value::as_str)
                == Some("none")
                && container
                    .pointer("/NetworkSettings/Networks")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|networks| networks.len() == 1 && networks.contains_key("none"));
            if !no_published_ports || !no_network {
                return Err(RuntimeError::InvalidContainerSpec(
                    "exec-stdio inference container must have no published ports and network mode none"
                        .into(),
                ));
            }
            return Ok(Some(InferenceContainerTransport::ExecStdio));
        }

        let expected_name = crate::inference_network::network_name(approval_id)
            .map_err(|error| RuntimeError::InvalidContainerSpec(error.to_string()))?;
        let network_label = labels
            .and_then(|value| value.get("qwark.network"))
            .and_then(serde_json::Value::as_str);
        if network_label != Some(expected_name.as_str()) {
            return Err(RuntimeError::InvalidContainerSpec(
                "inference container transport or network label is invalid".into(),
            ));
        }
        Ok(Some(InferenceContainerTransport::LegacyNetwork {
            approval_id: approval_id.to_owned(),
            network_name: expected_name,
        }))
    }

    async fn require_secure_inference_engine(&self) -> Result<(), RuntimeError> {
        let version = self
            .run(&[
                "version".into(),
                "--format".into(),
                "{{.Server.Version}}".into(),
            ])
            .await?;
        crate::inference_network::validate_engine_version(version.trim()).map_err(|error| {
            RuntimeError::Operation(format!("inference networking is unavailable: {error}"))
        })
    }

    pub(crate) async fn start_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        let transport = self.inference_container_transport(id).await?;
        if let Some(InferenceContainerTransport::LegacyNetwork { approval_id, .. }) = &transport {
            self.require_secure_inference_engine().await?;
            self.verify_inference_network(component_id, approval_id)
                .await?;
        }

        if let Err(start_error) = self.run(&["start".into(), id.into()]).await {
            if transport.is_some()
                && let Err(stop_error) = self
                    .run(&["stop".into(), "--time".into(), "10".into(), id.into()])
                    .await
            {
                tracing::error!(
                    container = %id,
                    error = %stop_error,
                    "Failed to stop inference container after Docker start returned an error"
                );
            }
            return Err(start_error);
        }

        match transport {
            Some(InferenceContainerTransport::ExecStdio) => {
                let endpoint = match self.start_exec_proxy(id).await {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        let _ = self
                            .run(&["stop".into(), "--time".into(), "10".into(), id.into()])
                            .await;
                        return Err(error);
                    }
                };
                if let Err(error) =
                    crate::inference_http::wait_until_ready(&endpoint, Duration::from_secs(300))
                        .await
                {
                    let _ = self.stop_exec_proxy(id).await;
                    if let Err(stop_error) = self
                        .run(&["stop".into(), "--time".into(), "10".into(), id.into()])
                        .await
                    {
                        tracing::error!(
                            container = %id,
                            error = %stop_error,
                            "Failed to stop inference container after readiness verification failed"
                        );
                    }
                    return Err(RuntimeError::Operation(format!(
                        "inference service did not become ready through the Docker exec tunnel: {error}"
                    )));
                }
                Ok(Some(endpoint))
            }
            Some(InferenceContainerTransport::LegacyNetwork { network_name, .. }) => {
                let inspect = self
                    .run(&["inspect".into(), "--type=container".into(), id.into()])
                    .await?;
                let endpoint = crate::inference_transport::endpoint_from_inspect_json_for_network(
                    &inspect,
                    &network_name,
                )
                .map_err(|error| {
                    RuntimeError::InvalidContainerSpec(format!(
                        "legacy inference endpoint verification failed: {error}"
                    ))
                })?;
                if let Err(error) =
                    crate::inference_http::wait_until_ready(&endpoint, Duration::from_secs(300))
                        .await
                {
                    let _ = self
                        .run(&["stop".into(), "--time".into(), "10".into(), id.into()])
                        .await;
                    return Err(RuntimeError::Operation(format!(
                        "legacy inference service did not become ready: {error}"
                    )));
                }
                Ok(Some(endpoint))
            }
            None => Ok(None),
        }
    }

    pub(crate) async fn stop_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        self.stop_exec_proxy(id).await?;
        self.run(&["stop".into(), "--time".into(), "10".into(), id.into()])
            .await?;
        Ok(())
    }

    pub(crate) async fn remove_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        let transport = self.inference_container_transport(id).await?;
        self.stop_exec_proxy(id).await?;
        // Deliberately omit --force and --volumes: removal must not silently
        // terminate a running workload or delete data stored in anonymous volumes.
        self.run(&["rm".into(), id.into()]).await?;
        if let Some(InferenceContainerTransport::LegacyNetwork {
            approval_id,
            network_name,
        }) = transport
            && let Err(error) = self
                .remove_inference_network(component_id, &approval_id)
                .await
        {
            tracing::warn!(
                component = %component_id,
                network = %network_name,
                error = %error,
                "Legacy inference container was removed but its network cleanup failed"
            );
        }
        Ok(())
    }

    fn require_container_permission(permissions: &PermissionSet) -> Result<(), RuntimeError> {
        if permissions.allows(&Permission::ContainerManagement) {
            Ok(())
        } else {
            Err(RuntimeError::PermissionDenied(
                "container_management permission has not been granted".into(),
            ))
        }
    }

    pub fn validate_container_id(id: &str) -> Result<(), RuntimeError> {
        if id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            Ok(())
        } else {
            Err(RuntimeError::InvalidContainerId)
        }
    }
}

#[async_trait]
impl ContainerRuntimeAdapter for DockerRuntime {
    async fn list_containers(
        &self,
        component_id: &str,
    ) -> Result<Vec<ContainerSummary>, RuntimeError> {
        DockerRuntime::list_containers(self, component_id).await
    }

    async fn find_container_by_approval(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        DockerRuntime::find_container_by_approval(self, component_id, approval_id).await
    }

    async fn cleanup_orphaned_inference_networks(&self) -> Result<usize, RuntimeError> {
        DockerRuntime::cleanup_orphaned_inference_networks(self).await
    }

    async fn create_container(
        &self,
        spec: &ContainerCreateSpec,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        DockerRuntime::create_container(self, spec, permissions, component_id, approval_id).await
    }

    async fn create_inference_container(
        &self,
        profile: &crate::workload::WorkloadProfile,
        model_file: &Path,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        DockerRuntime::create_inference_container(
            self,
            profile,
            model_file,
            permissions,
            component_id,
            approval_id,
        )
        .await
    }

    async fn start_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        DockerRuntime::start_container(self, id, permissions, component_id).await
    }

    async fn stop_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        DockerRuntime::stop_container(self, id, permissions, component_id).await
    }

    async fn remove_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        DockerRuntime::remove_container(self, id, permissions, component_id).await
    }
}

#[async_trait]
impl RuntimeAdapter for DockerRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            container_lifecycle: true,
            resource_limits: true,
            isolated_network: true,
            read_only_rootfs: true,
        }
    }

    async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
        match self
            .run(&[
                "info".into(),
                "--format".into(),
                "{{.ServerVersion}}".into(),
            ])
            .await
        {
            Ok(version) => Ok(RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Available,
                capabilities: self.capabilities(),
                detail: Some(format!("Docker Engine {}", version.trim())),
                diagnostic: None,
            }),
            Err(error) => Ok(RuntimeInfo {
                kind: RuntimeKind::Docker,
                health: RuntimeHealth::Unavailable,
                capabilities: self.capabilities(),
                detail: Some(error.to_string()),
                diagnostic: Some(runtime_diagnostic(&error).into()),
            }),
        }
    }
}

/// Podman CLI adapter. It mirrors the Docker adapter's controls for generic
/// containers: no shell, validated IDs, one-time approval labels, ownership
/// verification before every lifecycle operation, and a fixed restrictive
/// security profile. Remote Podman connections are rejected.
///
/// Inference workloads are not created by this adapter: they depend on the
/// Docker exec stdio tunnel and its post-create verification, which have no
/// Podman equivalent yet, so those operations report `NotImplemented`.
#[derive(Debug, Clone)]
pub struct PodmanRuntime {
    executable: String,
}

impl Default for PodmanRuntime {
    fn default() -> Self {
        #[cfg(windows)]
        let candidates = [
            r"C:\Program Files\RedHat\Podman\podman.exe",
            r"C:\Program Files\Podman\podman.exe",
        ];
        #[cfg(target_os = "macos")]
        let candidates = ["/opt/homebrew/bin/podman", "/usr/local/bin/podman"];
        #[cfg(all(unix, not(target_os = "macos")))]
        let candidates = ["/usr/bin/podman", "/usr/local/bin/podman"];
        let executable = candidates
            .iter()
            .find(|path| std::path::Path::new(path).is_file())
            .copied()
            .unwrap_or(candidates[0]);
        Self::new(executable)
    }
}

impl PodmanRuntime {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
        }
    }

    async fn run_cli(&self, args: &[String]) -> Result<String, RuntimeError> {
        if !std::path::Path::new(&self.executable).is_absolute() {
            return Err(RuntimeError::Operation(
                "Podman executable must be configured with an absolute path".into(),
            ));
        }
        let mut command = Command::new(&self.executable);
        command_environment(&mut command, &self.executable);
        let mut child = command
            .stdin(Stdio::null())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                RuntimeError::Operation(format!("unable to launch Podman CLI: {error}"))
            })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RuntimeError::Operation("Podman stdout pipe was not available".into())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            RuntimeError::Operation("Podman stderr pipe was not available".into())
        })?;
        let (stdout, stderr, status) = timeout(COMMAND_TIMEOUT, async {
            let stdout = read_bounded(stdout);
            let stderr = read_bounded(stderr);
            let status = async {
                child.wait().await.map_err(|error| {
                    RuntimeError::Operation(format!("unable to wait for Podman CLI: {error}"))
                })
            };
            tokio::try_join!(stdout, stderr, status)
        })
        .await
        .map_err(|_| RuntimeError::Timeout)??;
        if !status.success() {
            return Err(RuntimeError::Operation(format!(
                "Podman command failed ({status}): {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        String::from_utf8(stdout).map_err(|error| {
            RuntimeError::Operation(format!("Podman returned non-UTF-8 output: {error}"))
        })
    }

    /// Returns the engine version after confirming the engine is local.
    async fn probe(&self) -> Result<String, RuntimeError> {
        let output = self
            .run_cli(&["info".into(), "--format".into(), "json".into()])
            .await?;
        Self::parse_info(&output)
    }

    fn parse_info(output: &str) -> Result<String, RuntimeError> {
        let info: serde_json::Value = serde_json::from_str(output).map_err(|error| {
            RuntimeError::Operation(format!("Podman returned invalid info JSON: {error}"))
        })?;
        if info
            .pointer("/host/serviceIsRemote")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Err(RuntimeError::Operation(
                "Podman is configured with a remote connection; remote engines are disabled".into(),
            ));
        }
        Ok(info
            .pointer("/version/Version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_owned())
    }

    /// Every operation re-checks that the engine is local before running.
    async fn run(&self, args: &[String]) -> Result<String, RuntimeError> {
        self.probe().await?;
        self.run_cli(args).await
    }

    async fn verify_owner(&self, id: &str, component_id: &str) -> Result<(), RuntimeError> {
        DockerRuntime::validate_container_id(id)?;
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        let template = r#"{{ index .Config.Labels "qwark.managed" }}|{{ index .Config.Labels "qwark.component" }}"#;
        let output = self
            .run(&[
                "inspect".into(),
                "--format".into(),
                template.into(),
                id.into(),
            ])
            .await?;
        if output.trim() != format!("true|{component_id}") {
            return Err(RuntimeError::NotOwned);
        }
        Ok(())
    }

    fn require_container_permission(permissions: &PermissionSet) -> Result<(), RuntimeError> {
        if permissions.allows(&Permission::ContainerManagement) {
            Ok(())
        } else {
            Err(RuntimeError::PermissionDenied(
                "container_management permission has not been granted".into(),
            ))
        }
    }

    fn parse_listing(output: &str) -> Result<Vec<ContainerSummary>, RuntimeError> {
        output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let fields: Vec<&str> = line.splitn(4, '\t').collect();
                if fields.len() != 4 {
                    return Err(RuntimeError::Operation(
                        "unexpected Podman container listing format".into(),
                    ));
                }
                Ok(ContainerSummary {
                    id: fields[0].to_owned(),
                    name: fields[1].to_owned(),
                    state: fields[2].to_owned(),
                    status: fields[3].to_owned(),
                })
            })
            .collect()
    }
}

#[async_trait]
impl ContainerRuntimeAdapter for PodmanRuntime {
    async fn list_containers(
        &self,
        component_id: &str,
    ) -> Result<Vec<ContainerSummary>, RuntimeError> {
        if !crate::manifest::valid_id(component_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component ID".into(),
            ));
        }
        let output = self
            .run(&[
                "ps".into(),
                "-a".into(),
                "--filter".into(),
                "label=qwark.managed=true".into(),
                "--filter".into(),
                format!("label=qwark.component={component_id}"),
                "--no-trunc".into(),
                "--format".into(),
                "{{.ID}}\t{{.Names}}\t{{.State}}\t{{.Status}}".into(),
            ])
            .await?;
        Self::parse_listing(&output)
    }

    async fn find_container_by_approval(
        &self,
        component_id: &str,
        approval_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        if !crate::manifest::valid_id(component_id) || !valid_approval_id(approval_id) {
            return Err(RuntimeError::InvalidContainerSpec(
                "invalid component or approval ID".into(),
            ));
        }
        let output = self
            .run(&[
                "ps".into(),
                "-aq".into(),
                "--no-trunc".into(),
                "--filter".into(),
                "label=qwark.managed=true".into(),
                "--filter".into(),
                format!("label=qwark.component={component_id}"),
                "--filter".into(),
                format!("label=qwark.approval={approval_id}"),
            ])
            .await?;
        let mut ids = output.lines().map(str::trim).filter(|id| !id.is_empty());
        let Some(id) = ids.next() else {
            return Ok(None);
        };
        DockerRuntime::validate_container_id(id)?;
        if ids.next().is_some() {
            return Err(RuntimeError::Operation(
                "multiple containers match the same Qwark approval; refusing automatic recovery"
                    .into(),
            ));
        }
        Ok(Some(id.to_owned()))
    }

    async fn create_container(
        &self,
        spec: &ContainerCreateSpec,
        permissions: &PermissionSet,
        component_id: &str,
        approval_id: &str,
    ) -> Result<String, RuntimeError> {
        Self::require_container_permission(permissions)?;
        // Podman accepts the same hardened argument set as Docker.
        let args = DockerRuntime::build_create_args(spec, component_id, approval_id)?;
        let output = match self.run(&args).await {
            Ok(output) => output,
            Err(RuntimeError::Timeout) => {
                // Creation may have completed after the CLI was killed; the
                // one-time approval label makes the result discoverable.
                return match self
                    .find_container_by_approval(component_id, approval_id)
                    .await
                {
                    Ok(Some(id)) => Ok(id),
                    _ => Err(RuntimeError::Timeout),
                };
            }
            Err(error) => return Err(error),
        };
        let id = output.trim();
        DockerRuntime::validate_container_id(id)?;
        Ok(id.to_owned())
    }

    async fn create_inference_container(
        &self,
        _profile: &crate::workload::WorkloadProfile,
        _model_file: &Path,
        _permissions: &PermissionSet,
        _component_id: &str,
        _approval_id: &str,
    ) -> Result<String, RuntimeError> {
        Err(RuntimeError::NotImplemented(RuntimeKind::Podman))
    }

    async fn start_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<Option<String>, RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        self.run(&["start".into(), id.into()]).await?;
        Ok(None)
    }

    async fn stop_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        self.run(&["stop".into(), "--time".into(), "10".into(), id.into()])
            .await?;
        Ok(())
    }

    async fn remove_container(
        &self,
        id: &str,
        permissions: &PermissionSet,
        component_id: &str,
    ) -> Result<(), RuntimeError> {
        Self::require_container_permission(permissions)?;
        self.verify_owner(id, component_id).await?;
        // Deliberately omit --force and --volumes, as in the Docker adapter.
        self.run(&["rm".into(), id.into()]).await?;
        Ok(())
    }
}

#[async_trait]
impl RuntimeAdapter for PodmanRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Podman
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            container_lifecycle: true,
            resource_limits: true,
            isolated_network: true,
            read_only_rootfs: true,
        }
    }

    async fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
        match self.probe().await {
            Ok(version) => Ok(RuntimeInfo {
                kind: RuntimeKind::Podman,
                health: RuntimeHealth::Available,
                capabilities: self.capabilities(),
                detail: Some(format!("Podman Engine {version}")),
                diagnostic: None,
            }),
            Err(error) => Ok(RuntimeInfo {
                kind: RuntimeKind::Podman,
                health: RuntimeHealth::Unavailable,
                capabilities: self.capabilities(),
                detail: Some(error.to_string()),
                diagnostic: Some(runtime_diagnostic(&error).into()),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ContainerCreateSpec {
        ContainerCreateSpec {
            name: "qwark-demo".into(),
            image: format!("example/image@sha256:{}", "a".repeat(64)),
            command: vec!["/app/start".into(), "--safe-mode".into()],
            resources: default_container_resources(),
        }
    }

    fn inference_profile() -> crate::workload::WorkloadProfile {
        crate::workload::WorkloadProfile {
            kind: crate::workload::WorkloadKind::Inference,
            image: format!("ghcr.io/example/inference@sha256:{}", "a".repeat(64)),
            mounts: vec![crate::workload::DataMount {
                source: crate::workload::DataSource::ModelArtifacts,
                source_id: "managed-models".into(),
                access: crate::workload::MountAccess::ReadOnly,
                container_target: "/model.gguf".into(),
            }],
            cpu_millis: 2_000,
            memory_bytes: 2 * 1024 * 1024 * 1024,
            pids_limit: 128,
            read_only_rootfs: true,
            no_new_privileges: true,
            privileged: false,
            published_ports: Vec::new(),
            host_network: false,
        }
    }

    #[test]
    fn builds_restrictive_inference_container_arguments() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let directory = std::env::temp_dir().join(format!(
            "qwark-inference-models-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let model_path = directory.join("selected.gguf");
        std::fs::write(&model_path, b"GGUF model fixture").unwrap();
        let canonical = std::fs::canonicalize(&model_path).unwrap();
        let args = DockerRuntime::build_inference_workload_args(
            &inference_profile(),
            &canonical,
            "test-component",
            "ap-0123456789abcdef0123456789abcdef",
        )
        .unwrap();

        for expected in [
            "--name=qwark-inference-ap-0123456789abcdef0123456789abcdef",
            "--network=none",
            "--label=qwark.transport=exec-stdio",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--pids-limit=128",
            "--memory=2147483648",
            "--memory-swap=2147483648",
            "--cpus=2.000",
        ] {
            assert!(args.iter().any(|argument| argument == expected));
        }
        let mount = args
            .iter()
            .find(|argument| argument.starts_with("--mount="))
            .unwrap();
        assert!(mount.contains("target=/model.gguf,readonly"));
        assert!(mount.contains(canonical.to_str().unwrap()));
        assert!(
            args.iter()
                .any(|argument| argument == "--env=QWARK_MODEL_PATH=/model.gguf")
        );
        assert_eq!(args.last().unwrap(), &inference_profile().image);
        assert!(
            !args
                .iter()
                .any(|argument| argument.starts_with("--publish"))
        );

        std::fs::remove_file(model_path).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn verifies_effective_inference_container_security_configuration() {
        let directory =
            std::env::temp_dir().join(format!("qwark-inference-inspect-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let model_path = directory.join("selected.gguf");
        std::fs::write(&model_path, b"GGUF model fixture").unwrap();
        let canonical = std::fs::canonicalize(&model_path).unwrap();
        let source = canonical.to_str().unwrap();
        let profile = inference_profile();
        // Serialize the fixture instead of interpolating a Windows path into JSON:
        // backslashes in paths must be escaped by the JSON serializer.
        let inspect = serde_json::json!([{
            "Config": {
                "Image": profile.image,
                "User": "65532:65532",
                "Env": ["QWARK_MODEL_PATH=/model.gguf"],
                "Labels": {
                    "qwark.managed": "true",
                    "qwark.component": "test-component",
                    "qwark.approval": "ap-0123456789abcdef0123456789abcdef",
                    "qwark.workload": "inference",
                    "qwark.source": "managed-models",
                    "qwark.transport": "exec-stdio"
                }
            },
            "HostConfig": {
                "NetworkMode": "none",
                "ReadonlyRootfs": true,
                "Privileged": false,
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges:true"],
                "PidsLimit": 128,
                "Memory": 2147483648_u64,
                "MemorySwap": 2147483648_u64,
                "NanoCpus": 2000000000_u64,
                "Tmpfs": {"/tmp": "rw,noexec,nosuid,nodev,size=64m"},
                "Ulimits": [{"Name": "nofile", "Soft": 1024, "Hard": 1024}],
                "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0},
                "LogConfig": {
                    "Type": "json-file",
                    "Config": {"max-size": "10m", "max-file": "3"}
                },
                "PortBindings": {}
            },
            "NetworkSettings": {
                "Networks": {
                    "none": {}
                }
            },
            "Mounts": [
                {"Type": "bind", "Source": source, "Destination": "/model.gguf", "RW": false},
                {"Type": "tmpfs", "Source": "tmpfs", "Destination": "/tmp", "RW": true}
            ]
        }])
        .to_string();
        assert!(
            DockerRuntime::validate_inference_inspect(
                &inspect,
                &profile,
                &canonical,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef",
            )
            .is_ok()
        );

        let weakened = inspect.replace(r#""ReadonlyRootfs":true"#, r#""ReadonlyRootfs":false"#);
        assert!(
            DockerRuntime::validate_inference_inspect(
                &weakened,
                &profile,
                &canonical,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef",
            )
            .is_err()
        );

        // Every runtime constraint is checked against Docker's effective
        // inspect data, not merely assumed from the create arguments.
        for weakened_setting in ["tmpfs", "nofile", "restart", "logs", "model-path"] {
            let mut candidate: serde_json::Value =
                serde_json::from_str(&inspect).expect("valid inspect fixture");
            match weakened_setting {
                "tmpfs" => {
                    candidate[0]["HostConfig"]["Tmpfs"]["/tmp"] =
                        serde_json::json!("rw,nosuid,nodev,size=64m");
                }
                "nofile" => {
                    candidate[0]["HostConfig"]["Ulimits"][0]["Soft"] = serde_json::json!(4096);
                }
                "restart" => {
                    candidate[0]["HostConfig"]["RestartPolicy"]["Name"] =
                        serde_json::json!("always");
                }
                "logs" => {
                    candidate[0]["HostConfig"]["LogConfig"]["Config"]["max-size"] =
                        serde_json::json!("100m");
                }
                "model-path" => {
                    candidate[0]["Config"]["Env"] = serde_json::json!([]);
                }
                _ => unreachable!(),
            }
            assert!(
                DockerRuntime::validate_inference_inspect(
                    &candidate.to_string(),
                    &profile,
                    &canonical,
                    "test-component",
                    "ap-0123456789abcdef0123456789abcdef",
                )
                .is_err(),
                "weakened {weakened_setting} must be rejected"
            );
        }

        std::fs::remove_file(model_path).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_memory_profile_in_inference_docker_path() {
        let mut profile = inference_profile();
        profile.kind = crate::workload::WorkloadKind::Memory;
        profile.mounts[0].source = crate::workload::DataSource::MemoryVault;
        profile.mounts[0].access = crate::workload::MountAccess::ReadWrite;
        profile.mounts[0].container_target = "/vault".into();
        assert!(
            DockerRuntime::build_inference_workload_args(
                &profile,
                Path::new("/nonexistent"),
                "test-component",
                "ap-0123456789abcdef0123456789abcdef",
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_model_mount_sources() {
        use std::{
            os::unix::fs::symlink,
            sync::atomic::{AtomicU64, Ordering},
        };
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let root = std::env::temp_dir().join(format!(
            "qwark-inference-symlink-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let target = root.join("target.gguf");
        let link = root.join("link.gguf");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&target, b"GGUF model fixture").unwrap();
        symlink(&target, &link).unwrap();

        assert!(
            DockerRuntime::build_inference_workload_args(
                &inference_profile(),
                &link,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef",
            )
            .is_err()
        );

        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(target).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_common_runtime_probe_failures() {
        assert_eq!(runtime_diagnostic(&RuntimeError::Timeout), "probe_timeout");
        assert_eq!(
            runtime_diagnostic(&RuntimeError::Operation(
                "unable to launch Docker CLI: No such file or directory".into()
            )),
            "executable_not_found"
        );
        assert_eq!(
            runtime_diagnostic(&RuntimeError::Operation(
                "unable to launch Docker CLI: Permission denied".into()
            )),
            "executable_permission_denied"
        );
        assert_eq!(
            runtime_diagnostic(&RuntimeError::Operation(
                "Cannot connect to the Docker daemon".into()
            )),
            "daemon_unavailable"
        );
        assert_eq!(
            runtime_diagnostic(&RuntimeError::Operation(
                "Docker returned invalid JSON".into()
            )),
            "invalid_runtime_response"
        );
    }

    #[test]
    fn docker_endpoint_policy_rejects_remote_contexts() {
        for endpoint in [
            "ssh://docker@example.com",
            "tcp://192.0.2.10:2375",
            "tcp://docker.example.com:2375",
            "http://127.0.0.1:2375",
            "",
        ] {
            assert!(
                validate_local_docker_endpoint(endpoint).is_err(),
                "unexpectedly accepted {endpoint}"
            );
        }
    }

    #[test]
    fn docker_endpoint_policy_accepts_loopback_tcp() {
        for endpoint in [
            "tcp://127.0.0.1:2375",
            "tcp://localhost:2375",
            "tcp://[::1]:2375",
        ] {
            assert!(
                validate_local_docker_endpoint(endpoint).is_ok(),
                "{endpoint}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn docker_endpoint_policy_accepts_unix_sockets() {
        assert!(validate_local_docker_endpoint("unix:///var/run/docker.sock").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn docker_endpoint_policy_accepts_local_named_pipes() {
        assert!(validate_local_docker_endpoint("npipe:////./pipe/docker_engine").is_ok());
    }

    #[tokio::test]
    async fn podman_probe_rejects_relative_executable_paths() {
        let runtime = PodmanRuntime::new("podman");
        let info = runtime.health().await.unwrap();
        assert_eq!(info.kind, RuntimeKind::Podman);
        assert_eq!(info.health, RuntimeHealth::Unavailable);
        assert!(
            info.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("absolute path"))
        );
    }

    #[test]
    fn rejects_non_hex_container_ids() {
        assert!(DockerRuntime::validate_container_id("not-a-container").is_err());
        assert!(DockerRuntime::validate_container_id("../../../etc").is_err());
    }

    #[test]
    fn accepts_full_container_id() {
        assert!(DockerRuntime::validate_container_id(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn requires_explicit_container_permission() {
        assert!(DockerRuntime::require_container_permission(&PermissionSet::default()).is_err());
        let mut permissions = PermissionSet::default();
        permissions.grant(Permission::ContainerManagement);
        assert!(DockerRuntime::require_container_permission(&permissions).is_ok());
    }

    #[test]
    fn container_creation_uses_restrictive_defaults() {
        let args = DockerRuntime::build_create_args(
            &spec(),
            "test-component",
            "ap-0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        for required in [
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--pids-limit=128",
            "--memory=536870912",
            "--memory-swap=536870912",
            "--cpus=1.000",
            "--user=65532:65532",
            "--log-driver=json-file",
            "--log-opt=max-size=10m",
            "--log-opt=max-file=3",
        ] {
            assert!(args.iter().any(|argument| argument == required));
        }
        assert!(
            !args
                .iter()
                .any(|argument| argument.starts_with("--privileged"))
        );
        assert!(!args.iter().any(|argument| argument.starts_with("--volume")));
        assert!(
            !args
                .iter()
                .any(|argument| argument.starts_with("--publish"))
        );
    }

    #[test]
    fn applies_requested_cpu_memory_and_pid_limits() {
        let mut value = spec();
        value.resources.cpu_millis = 2_500;
        value.resources.memory_bytes = 1024 * 1024 * 1024;
        value.resources.pids = 64;
        let args = DockerRuntime::build_create_args(
            &value,
            "test-component",
            "ap-0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        for required in [
            "--pids-limit=64",
            "--memory=1073741824",
            "--memory-swap=1073741824",
            "--cpus=2.500",
        ] {
            assert!(args.iter().any(|argument| argument == required));
        }
    }

    #[test]
    fn rejects_gpu_memory_limits_until_the_runtime_can_enforce_them() {
        let mut value = spec();
        value.resources.gpu_memory_bytes = 1024;
        let error = DockerRuntime::build_create_args(
            &value,
            "test-component",
            "ap-0123456789abcdef0123456789abcdef",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support GPU memory limits")
        );
    }

    #[test]
    fn scopes_containers_to_component_and_approval_labels() {
        let args = DockerRuntime::build_create_args(
            &spec(),
            "component-a",
            "ap-0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        assert!(args.iter().any(|arg| arg == "--label=qwark.managed=true"));
        assert!(
            args.iter()
                .any(|arg| arg == "--label=qwark.component=component-a")
        );
        assert!(
            args.iter()
                .any(|arg| arg == "--label=qwark.approval=ap-0123456789abcdef0123456789abcdef")
        );
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(args[separator + 1].starts_with("example/image@sha256:"));
    }

    #[test]
    fn rejects_image_repositories_starting_with_a_dash() {
        let mut value = spec();
        value.image = format!("-w/@sha256:{}", "a".repeat(64));
        assert!(
            DockerRuntime::build_create_args(
                &value,
                "component-a",
                "ap-0123456789abcdef0123456789abcdef",
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_mutable_or_malformed_image_references() {
        let mut value = spec();
        value.image = "example/image:latest".into();
        assert!(
            DockerRuntime::build_create_args(
                &value,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef"
            )
            .is_err()
        );
        value.image = format!("example/image@sha256:{}", "z".repeat(64));
        assert!(
            DockerRuntime::build_create_args(
                &value,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef"
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn docker_integration_cleans_an_empty_owned_inference_network() {
        if std::env::var("QWARK_DOCKER_INTEGRATION").as_deref() != Ok("1") {
            return;
        }

        let runtime = DockerRuntime::default();
        runtime.require_secure_inference_engine().await.unwrap();

        let approval_id = format!("ap-{}", uuid::Uuid::new_v4().simple());
        let network_name = crate::inference_network::network_name(&approval_id).unwrap();
        let network_args =
            crate::inference_network::create_network_args("qwark-ci", &approval_id).unwrap();
        runtime.run(&network_args).await.unwrap();

        let removed = runtime.cleanup_orphaned_inference_networks().await.unwrap();
        assert!(removed >= 1, "expected the test network to be removed");
        assert!(
            runtime
                .run(&["network".into(), "inspect".into(), network_name])
                .await
                .is_err(),
            "the orphaned network should no longer exist"
        );
    }

    #[tokio::test]
    async fn docker_integration_recovers_container_by_durable_approval_label() {
        if std::env::var("QWARK_DOCKER_INTEGRATION").as_deref() != Ok("1") {
            return;
        }

        let image = std::env::var("QWARK_DOCKER_INTEGRATION_IMAGE")
            .expect("Docker integration image digest must be configured");
        let runtime = DockerRuntime::default();
        let mut permissions = PermissionSet::default();
        permissions.grant(Permission::ContainerManagement);

        let approval_id = format!("ap-{}", uuid::Uuid::new_v4().simple());
        let component_id = "qwark-ci";
        let mut create_spec = spec();
        create_spec.name = format!("qwark-recovery-{}", uuid::Uuid::new_v4().simple());
        create_spec.image = image;

        // Simulate a Core crash after Docker created the container but before
        // the managed-container record was committed to durable storage.
        let container_id = runtime
            .create_container(&create_spec, &permissions, component_id, &approval_id)
            .await
            .unwrap();
        let recovered = runtime
            .find_container_by_approval(component_id, &approval_id)
            .await;

        // Always remove the fixture before asserting so a failed lookup does
        // not leave an orphan in the CI Docker daemon.
        runtime
            .remove_container(&container_id, &permissions, component_id)
            .await
            .unwrap();
        assert_eq!(recovered.unwrap().as_deref(), Some(container_id.as_str()));
    }

    #[tokio::test]
    async fn docker_integration_runs_full_inference_lifecycle() {
        if std::env::var("QWARK_DOCKER_INTEGRATION").as_deref() != Ok("1") {
            return;
        }

        use crate::{
            chat::{ChatStreamEvent, InferenceBackend},
            manifest::Permission,
            permission::PermissionSet,
            storage::{Message, ModelRecord},
        };

        let image = std::env::var("QWARK_DOCKER_INTEGRATION_IMAGE")
            .expect("Docker integration image digest must be configured");
        let runtime = DockerRuntime::default();
        let mut permissions = PermissionSet::default();
        permissions.grant(Permission::ContainerManagement);

        let mut profile = inference_profile();
        profile.image = image;
        let approval_id = format!("ap-{}", uuid::Uuid::new_v4().simple());
        let component_id = "qwark-ci";
        let directory = std::env::temp_dir().join(format!(
            "qwark-docker-e2e-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&directory).unwrap();

        let model_file = directory.join("fixture.gguf");
        let mut model_bytes = vec![0_u8; 24];
        model_bytes[..4].copy_from_slice(b"GGUF");
        model_bytes[4..8].copy_from_slice(&3_u32.to_le_bytes());
        std::fs::write(&model_file, model_bytes).unwrap();
        let model_file = std::fs::canonicalize(model_file).unwrap();

        let container_id = runtime
            .create_inference_container(
                &profile,
                &model_file,
                &permissions,
                component_id,
                &approval_id,
            )
            .await
            .unwrap();

        let exercise: Result<(), String> = async {
            let endpoint = match runtime
                .start_container(&container_id, &permissions, component_id)
                .await
            {
                Ok(Some(endpoint)) => endpoint,
                Ok(None) => return Err("inference start returned no endpoint".into()),
                Err(error) => {
                    let logs = runtime
                        .run(&["logs".into(), container_id.clone()])
                        .await
                        .unwrap_or_default();
                    return Err(format!("{error}; fixture container logs: {logs}"));
                }
            };
            if !endpoint.starts_with("http://127.0.0.1:") {
                return Err("inference endpoint was not bound to host loopback".into());
            }

            let backend = crate::inference_http::LocalOpenAiBackend::with_timeout(
                &endpoint,
                Duration::from_secs(15),
            )?;
            let model = ModelRecord {
                id: "fixture-model".into(),
                name: "Docker integration fixture".into(),
                format: "gguf".into(),
                relative_path: "fixture.gguf".into(),
                size_bytes: 24,
                sha256: None,
                license: None,
                created_at: String::new(),
            };
            let context = vec![Message {
                id: "fixture-message".into(),
                conversation_id: "fixture-conversation".into(),
                sequence: 1,
                role: "user".into(),
                content: "Return a short fixture response".into(),
                created_at: String::new(),
            }];
            let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(16);
            let generated = backend.generate(&model, &context, Some(events_tx)).await?;
            if generated != "Qwark fixture" {
                return Err(format!("unexpected streamed completion: {generated}"));
            }
            let mut streamed_tokens = String::new();
            while let Some(event) = events_rx.recv().await {
                if let ChatStreamEvent::Token { content } = event {
                    streamed_tokens.push_str(&content);
                }
            }
            if streamed_tokens != generated {
                return Err("streamed token events did not match the completion".into());
            }

            let response = reqwest::Client::new()
                .post(format!("{endpoint}/v1/chat/completions"))
                .json(&serde_json::json!({
                    "model": "fixture-model",
                    "messages": [{"role": "user", "content": "hello"}],
                    "stream": false
                }))
                .send()
                .await
                .map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!(
                    "non-streaming completion returned {}",
                    response.status()
                ));
            }
            let response: serde_json::Value =
                response.json().await.map_err(|error| error.to_string())?;
            if response
                .pointer("/choices/0/message/content")
                .and_then(|value| value.as_str())
                != Some("Qwark fixture")
            {
                return Err("non-streaming completion returned an unexpected response".into());
            }

            // Multiple independent requests must be served concurrently by the
            // per-container proxy without sharing or corrupting their streams.
            let concurrent_client = reqwest::Client::new();
            let make_request = |message: &'static str| {
                let client = concurrent_client.clone();
                let endpoint = endpoint.clone();
                async move {
                    let response = client
                        .post(format!("{endpoint}/v1/chat/completions"))
                        .json(&serde_json::json!({
                            "model": "fixture-model",
                            "messages": [{"role": "user", "content": message}],
                            "stream": false
                        }))
                        .send()
                        .await
                        .map_err(|error| error.to_string())?;
                    if !response.status().is_success() {
                        return Err(format!(
                            "concurrent completion returned {}",
                            response.status()
                        ));
                    }
                    let body: serde_json::Value =
                        response.json().await.map_err(|error| error.to_string())?;
                    if body
                        .pointer("/choices/0/message/content")
                        .and_then(|value| value.as_str())
                        != Some("Qwark fixture")
                    {
                        return Err(
                            "concurrent completion returned an unexpected response".to_owned()
                        );
                    }
                    Ok::<(), String>(())
                }
            };
            tokio::try_join!(
                make_request("concurrent request one"),
                make_request("concurrent request two"),
                make_request("concurrent request three")
            )?;

            // Independent SSE requests must make progress concurrently and
            // complete without their events being interleaved or truncated.
            let open_slow_stream = |message: &'static str| {
                let client = concurrent_client.clone();
                let endpoint = endpoint.clone();
                async move {
                    client
                        .post(format!("{endpoint}/v1/chat/completions"))
                        .header(reqwest::header::CONNECTION, "close")
                        .json(&serde_json::json!({
                            "model": "fixture-model",
                            "messages": [{"role": "user", "content": message}],
                            "stream": true,
                            "slow_stream": true
                        }))
                        .send()
                        .await
                        .map_err(|error| format!("unable to open concurrent SSE stream: {error}"))
                }
            };
            let (mut stream_one, mut stream_two) = tokio::try_join!(
                open_slow_stream("concurrent SSE stream one"),
                open_slow_stream("concurrent SSE stream two")
            )?;
            if !stream_one.status().is_success() || !stream_two.status().is_success() {
                return Err(format!(
                    "concurrent SSE streams returned {} and {}",
                    stream_one.status(),
                    stream_two.status()
                ));
            }
            let (first_one, first_two) = tokio::try_join!(
                timeout(Duration::from_secs(5), stream_one.chunk()),
                timeout(Duration::from_secs(5), stream_two.chunk())
            )
            .map_err(|error| format!("concurrent SSE stream failed: {error}"))?;
            let first_one = first_one
                .map_err(|error| format!("first SSE stream failed: {error}"))?
                .ok_or_else(|| {
                    "first concurrent SSE stream ended before its first chunk".to_owned()
                })?;
            let first_two = first_two
                .map_err(|error| format!("second SSE stream failed: {error}"))?
                .ok_or_else(|| {
                    "second concurrent SSE stream ended before its first chunk".to_owned()
                })?;

            let drain_one = async {
                let mut body = first_one.to_vec();
                loop {
                    match stream_one.chunk().await {
                        Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                        Ok(None) => return Ok::<Vec<u8>, String>(body),
                        Err(error) => {
                            return Err(format!("first concurrent SSE stream failed: {error}"));
                        }
                    }
                }
            };
            let drain_two = async {
                let mut body = first_two.to_vec();
                loop {
                    match stream_two.chunk().await {
                        Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                        Ok(None) => return Ok::<Vec<u8>, String>(body),
                        Err(error) => {
                            return Err(format!("second concurrent SSE stream failed: {error}"));
                        }
                    }
                }
            };
            let (body_one, body_two) = timeout(Duration::from_secs(12), async {
                tokio::try_join!(drain_one, drain_two)
            })
            .await
            .map_err(|_| "concurrent SSE streams did not finish within 12 seconds".to_owned())??;
            for (name, body) in [("first", body_one), ("second", body_two)] {
                let event_count = body
                    .windows(b"data: ".len())
                    .filter(|window| *window == b"data: ")
                    .count();
                if event_count != 40 {
                    return Err(format!(
                        "{name} concurrent SSE stream delivered {event_count} of 40 expected events"
                    ));
                }
            }

            // Cancelling the client side must close its dedicated exec tunnel;
            // a subsequent request must still be served by the same proxy.
            let mut cancelled_stream = concurrent_client
                .post(format!("{endpoint}/v1/chat/completions"))
                .json(&serde_json::json!({
                    "model": "fixture-model",
                    "messages": [{"role": "user", "content": "cancel this stream"}],
                    "stream": true,
                    "slow_stream": true
                }))
                .send()
                .await
                .map_err(|error| format!("unable to open client-cancellation stream: {error}"))?;
            timeout(Duration::from_secs(5), cancelled_stream.chunk())
                .await
                .map_err(|_| {
                    "client-cancellation stream did not produce its first chunk".to_owned()
                })?
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    "client-cancellation stream ended before its first chunk".to_owned()
                })?;
            drop(cancelled_stream);
            tokio::time::sleep(Duration::from_millis(100)).await;
            let after_cancel = concurrent_client
                .post(format!("{endpoint}/v1/chat/completions"))
                .json(&serde_json::json!({
                    "model": "fixture-model",
                    "messages": [{"role": "user", "content": "request after cancellation"}],
                    "stream": false
                }))
                .send()
                .await
                .map_err(|error| format!("proxy failed after client cancellation: {error}"))?;
            if !after_cancel.status().is_success() {
                return Err(format!(
                    "request after client cancellation returned {}",
                    after_cancel.status()
                ));
            }

            // Keep a real streaming request open while stopping the container.
            // The runtime must close the host proxy and terminate its dedicated
            // docker exec tunnel rather than leaving the client hanging.
            let mut slow_stream = reqwest::Client::new()
                .post(format!("{endpoint}/v1/chat/completions"))
                .json(&serde_json::json!({
                    "model": "fixture-model",
                    "messages": [{"role": "user", "content": "hold this stream open"}],
                    "stream": true,
                    "slow_stream": true
                }))
                .send()
                .await
                .map_err(|error| format!("unable to open cancellation test stream: {error}"))?;
            if !slow_stream.status().is_success() {
                return Err(format!(
                    "cancellation stream returned {}",
                    slow_stream.status()
                ));
            }
            timeout(Duration::from_secs(5), slow_stream.chunk())
                .await
                .map_err(|_| "cancellation stream did not produce its first chunk".to_owned())?
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "cancellation stream ended before its first chunk".to_owned())?;

            runtime
                .stop_container(&container_id, &permissions, component_id)
                .await
                .map_err(|error| error.to_string())?;

            // Stopping the container must terminate an already-open streaming
            // response, not merely make new connections to the proxy fail.
            let stream_termination = timeout(Duration::from_secs(3), async {
                loop {
                    match slow_stream.chunk().await {
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(_) => return,
                    }
                }
            })
            .await;
            if stream_termination.is_err() {
                return Err(
                    "in-flight streaming request remained open after container stop".into(),
                );
            }

            if reqwest::get(format!("{endpoint}/health")).await.is_ok() {
                return Err("the local inference proxy remained reachable after stop".into());
            }

            let restarted_endpoint = runtime
                .start_container(&container_id, &permissions, component_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "restarted inference container returned no endpoint".to_owned())?;
            if !restarted_endpoint.starts_with("http://127.0.0.1:") {
                return Err("restarted inference endpoint was not bound to host loopback".into());
            }
            runtime
                .stop_container(&container_id, &permissions, component_id)
                .await
                .map_err(|error| error.to_string())?;
            if reqwest::get(format!("{restarted_endpoint}/health"))
                .await
                .is_ok()
            {
                return Err("the restarted inference proxy remained reachable after stop".into());
            }
            Ok(())
        }
        .await;

        // Always attempt a graceful stop before the ownership-checked removal,
        // including when a chat or readiness assertion fails.
        let _ = runtime
            .stop_container(&container_id, &permissions, component_id)
            .await;
        let cleanup = runtime
            .remove_container(&container_id, &permissions, component_id)
            .await;
        let _ = std::fs::remove_dir_all(&directory);

        assert!(exercise.is_ok(), "inference lifecycle failed: {exercise:?}");
        assert!(cleanup.is_ok(), "inference cleanup failed: {cleanup:?}");
        assert!(
            runtime
                .run(&["inspect".into(), "--type=container".into(), container_id])
                .await
                .is_err(),
            "the inference container should have been removed"
        );
    }

    #[tokio::test]
    async fn docker_integration_runs_real_gguf_with_reference_image() {
        if std::env::var("QWARK_DOCKER_REFERENCE_INTEGRATION").as_deref() != Ok("1") {
            return;
        }

        use crate::manifest::Permission;
        use crate::permission::PermissionSet;

        let image = std::env::var("QWARK_DOCKER_REFERENCE_IMAGE")
            .expect("reference inference image digest must be configured");
        let model_file = std::env::var("QWARK_DOCKER_REFERENCE_MODEL")
            .expect("pinned GGUF test model path must be configured");
        let model_file = std::fs::canonicalize(model_file).unwrap();
        let metadata = std::fs::metadata(&model_file).unwrap();
        assert!(metadata.len() > 24, "test GGUF model must not be empty");

        let runtime = DockerRuntime::default();
        let mut permissions = PermissionSet::default();
        permissions.grant(Permission::ContainerManagement);

        let mut profile = inference_profile();
        profile.image = image;
        let approval_id = format!("ap-{}", uuid::Uuid::new_v4().simple());
        let component_id = "qwark-reference-ci";
        let container_id = runtime
            .create_inference_container(
                &profile,
                &model_file,
                &permissions,
                component_id,
                &approval_id,
            )
            .await
            .unwrap();

        let exercise: Result<(), String> = async {
            let endpoint = match runtime
                .start_container(&container_id, &permissions, component_id)
                .await
            {
                Ok(Some(endpoint)) => endpoint,
                Ok(None) => return Err("reference inference start returned no endpoint".into()),
                Err(error) => {
                    let logs = runtime
                        .run(&["logs".into(), container_id.clone()])
                        .await
                        .unwrap_or_default();
                    return Err(format!("{error}; reference container logs: {logs}"));
                }
            };
            if !endpoint.starts_with("http://127.0.0.1:") {
                return Err("reference inference endpoint was not bound to host loopback".into());
            }

            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(60))
                .build()
                .map_err(|error| error.to_string())?;
            // Each HTTP request gets its own Docker exec tunnel. Do not let
            // reqwest reuse a keep-alive connection after llama-server or the
            // stdio bridge has closed that tunnel.
            let response = match client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{"role": "user", "content": "Reply with a short greeting."}],
                    "max_tokens": 8,
                    "temperature": 0.0,
                    "stream": false
                }))
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    let logs = runtime
                        .run(&["logs".into(), container_id.clone()])
                        .await
                        .unwrap_or_default();
                    let inspect = runtime
                        .run(&[
                            "inspect".into(),
                            "--format".into(),
                            "{{json .State}}".into(),
                            container_id.clone(),
                        ])
                        .await
                        .unwrap_or_default();
                    return Err(format!(
                        "real GGUF chat request failed: {error}; container state: {inspect}; container logs: {logs}"
                    ));
                }
            };
            let status = response.status();
            let body = response.text().await.map_err(|error| error.to_string())?;
            if !status.is_success() {
                return Err(format!("real GGUF chat returned {status}: {body}"));
            }
            let response: serde_json::Value =
                serde_json::from_str(&body).map_err(|error| format!("{error}: {body}"))?;
            if response
                .pointer("/choices/0/message/content")
                .and_then(serde_json::Value::as_str)
                .is_none()
            {
                return Err(format!(
                    "real GGUF chat response omitted message content: {body}"
                ));
            }

            // Each HTTP request gets its own Docker exec tunnel. Do not let
            // reqwest reuse a keep-alive connection after llama-server or the
            // stdio bridge has closed that tunnel.
            let response = match client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{"role": "user", "content": "Continue briefly."}],
                    "max_tokens": 8,
                    "temperature": 0.0,
                    "stream": true
                }))
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    let logs = runtime
                        .run(&["logs".into(), container_id.clone()])
                        .await
                        .unwrap_or_default();
                    let inspect = runtime
                        .run(&[
                            "inspect".into(),
                            "--format".into(),
                            "{{json .State}}".into(),
                            container_id.clone(),
                        ])
                        .await
                        .unwrap_or_default();
                    return Err(format!(
                        "real GGUF streaming request failed: {error}; container state: {inspect}; container logs: {logs}"
                    ));
                }
            };
            let status = response.status();
            let stream = match response.text().await {
                Ok(stream) => stream,
                Err(error) => {
                    let logs = runtime
                        .run(&["logs".into(), container_id.clone()])
                        .await
                        .unwrap_or_default();
                    let inspect = runtime
                        .run(&[
                            "inspect".into(),
                            "--format".into(),
                            "{{json .State}}".into(),
                            container_id.clone(),
                        ])
                        .await
                        .unwrap_or_default();
                    return Err(format!(
                        "reading real GGUF streaming response failed: {error}; container state: {inspect}; container logs: {logs}"
                    ));
                }
            };
            if !status.is_success() || !stream.contains("data: [DONE]") {
                return Err(format!("real GGUF streaming failed ({status}): {stream}"));
            }
            let streamed_content = stream
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter(|data| *data != "[DONE]")
                .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                .filter_map(|event| {
                    event
                        .pointer("/choices/0/delta/content")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect::<String>();
            if streamed_content.trim().is_empty() {
                return Err(format!(
                    "real GGUF streaming completed without any token content: {stream}"
                ));
            }

            // Two independent streams must be able to make progress at the same time.
            // Each request receives its own Docker exec tunnel; this exercises the
            // real llama.cpp server and proxy rather than only the HTTP test fixture.
            let first_concurrent = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{"role": "user", "content": "Give one brief fact about filesystems."}],
                    "max_tokens": 12,
                    "temperature": 0.0,
                    "stream": true
                }))
                .send();
            let second_concurrent = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{"role": "user", "content": "Give one brief fact about networking."}],
                    "max_tokens": 12,
                    "temperature": 0.0,
                    "stream": true
                }))
                .send();
            let (first_concurrent, second_concurrent) =
                tokio::join!(first_concurrent, second_concurrent);
            let first_concurrent = first_concurrent
                .map_err(|error| format!("first concurrent GGUF stream failed: {error}"))?;
            let second_concurrent = second_concurrent
                .map_err(|error| format!("second concurrent GGUF stream failed: {error}"))?;
            if !first_concurrent.status().is_success() || !second_concurrent.status().is_success() {
                return Err(format!(
                    "concurrent GGUF streams returned {} and {}",
                    first_concurrent.status(),
                    second_concurrent.status()
                ));
            }
            let (first_body, second_body) =
                tokio::join!(first_concurrent.text(), second_concurrent.text());
            let first_body = first_body
                .map_err(|error| format!("reading first concurrent GGUF stream failed: {error}"))?;
            let second_body = second_body
                .map_err(|error| format!("reading second concurrent GGUF stream failed: {error}"))?;
            for (name, body) in [("first", first_body), ("second", second_body)] {
                if !body.contains("data: [DONE]") {
                    return Err(format!("{name} concurrent GGUF stream did not complete: {body}"));
                }
                let has_content = body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter(|data| *data != "[DONE]")
                    .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .any(|event| {
                        event
                            .pointer("/choices/0/delta/content")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|content| !content.is_empty())
                    });
                if !has_content {
                    return Err(format!("{name} concurrent GGUF stream returned no token content: {body}"));
                }
            }

            // Exercise client-side cancellation against the real llama.cpp
            // server. A long generation is opened, one SSE chunk is consumed,
            // then the response is dropped to close its dedicated exec tunnel.
            let mut cancelled_response = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{
                        "role": "user",
                        "content": "Write a detailed explanation of how operating systems schedule processes, covering context switches, fairness, priorities, and concurrency."
                    }],
                    "max_tokens": 256,
                    "temperature": 0.0,
                    "stream": true
                }))
                .send()
                .await
                .map_err(|error| format!("unable to open real GGUF cancellation stream: {error}"))?;
            if !cancelled_response.status().is_success() {
                return Err(format!(
                    "real GGUF cancellation stream returned {}",
                    cancelled_response.status()
                ));
            }
            // HTTP body chunks are not guaranteed to align with SSE event
            // boundaries. Buffer complete lines until an actual token event
            // has been parsed; only then cancel the in-flight generation.
            let mut sse_buffer = Vec::new();
            let token_received = loop {
                let chunk = timeout(Duration::from_secs(30), cancelled_response.chunk())
                    .await
                    .map_err(|_| "real GGUF cancellation stream produced no token event within 30 seconds".to_owned())?
                    .map_err(|error| format!("reading real GGUF cancellation stream failed: {error}"))?
                    .ok_or_else(|| "real GGUF cancellation stream ended before a token event".to_owned())?;
                sse_buffer.extend_from_slice(&chunk);

                let mut token_found = false;
                while let Some(newline) = sse_buffer.iter().position(|byte| *byte == b'\n') {
                    let line = sse_buffer.drain(..=newline).collect::<Vec<_>>();
                    let line = String::from_utf8_lossy(&line);
                    let Some(data) = line.trim_end().strip_prefix("data: ") else {
                        continue;
                    };
                    if data == "[DONE]" {
                        return Err("real GGUF cancellation stream completed before a token event".into());
                    }
                    let event: serde_json::Value = serde_json::from_str(data)
                        .map_err(|error| format!("invalid SSE event before cancellation: {error}"))?;
                    if event
                        .pointer("/choices/0/delta/content")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|content| !content.is_empty())
                    {
                        token_found = true;
                        break;
                    }
                }
                if token_found {
                    break true;
                }
            };
            if !token_received {
                return Err("real GGUF cancellation stream did not deliver a token".into());
            }
            drop(cancelled_response);
            tokio::time::sleep(Duration::from_millis(250)).await;

            // Cancellation must not poison the server or its proxy: a fresh
            // completion must still succeed on the same running container.
            let recovery = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .header(reqwest::header::CONNECTION, "close")
                .json(&serde_json::json!({
                    "model": "qwark-reference",
                    "messages": [{"role": "user", "content": "Reply with one short word."}],
                    "max_tokens": 8,
                    "temperature": 0.0,
                    "stream": false
                }))
                .send()
                .await
                .map_err(|error| format!("real GGUF request failed after cancellation: {error}"))?;
            if !recovery.status().is_success() {
                let body = recovery.text().await.unwrap_or_default();
                return Err(format!("real GGUF recovery request returned an error: {body}"));
            }
            let recovery_body: serde_json::Value = recovery
                .json()
                .await
                .map_err(|error| format!("invalid real GGUF recovery response: {error}"))?;
            if recovery_body
                .pointer("/choices/0/message/content")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(format!(
                    "real GGUF recovery response omitted content: {recovery_body}"
                ));
            }

            runtime
                .stop_container(&container_id, &permissions, component_id)
                .await
                .map_err(|error| error.to_string())?;
            if client
                .get(format!("{endpoint}/health"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return Err("reference inference proxy remained reachable after stop".into());
            }

            let restarted_endpoint = runtime
                .start_container(&container_id, &permissions, component_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "restarted reference inference returned no endpoint".to_owned())?;
            let health = client
                .get(format!("{restarted_endpoint}/health"))
                .send()
                .await
                .map_err(|error| error.to_string())?;
            if !health.status().is_success() {
                return Err(format!(
                    "restarted reference inference readiness returned {}",
                    health.status()
                ));
            }
            Ok(())
        }
        .await;

        let _ = runtime
            .stop_container(&container_id, &permissions, component_id)
            .await;
        let cleanup = runtime
            .remove_container(&container_id, &permissions, component_id)
            .await;

        assert!(
            exercise.is_ok(),
            "real GGUF reference inference failed: {exercise:?}"
        );
        assert!(
            cleanup.is_ok(),
            "reference inference cleanup failed: {cleanup:?}"
        );
        assert!(
            runtime
                .run(&[
                    "inspect".into(),
                    "--type=container".into(),
                    container_id.clone()
                ])
                .await
                .is_err(),
            "the reference inference container should have been removed"
        );
    }

    #[test]
    fn rejects_invalid_names_and_oversized_commands() {
        let mut value = spec();
        value.name = "../host".into();
        assert!(
            DockerRuntime::build_create_args(
                &value,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef"
            )
            .is_err()
        );
        value = spec();
        value.command = vec!["x".repeat(MAX_ARGUMENT_LENGTH + 1)];
        assert!(
            DockerRuntime::build_create_args(
                &value,
                "test-component",
                "ap-0123456789abcdef0123456789abcdef"
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    mod podman_fake {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        /// Writes a fake `podman` that logs its arguments and answers the
        /// commands the adapter issues.
        fn fake_podman(remote: bool, owner: &str) -> (std::path::PathBuf, std::path::PathBuf) {
            let dir =
                std::env::temp_dir().join(format!("qwark-fake-podman-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("calls.log");
            let script = dir.join("podman");
            let body = format!(
                r#"#!/bin/sh
echo "$@" >> '{log}'
case "$1" in
  info) echo '{{"host":{{"serviceIsRemote":{remote}}},"version":{{"Version":"5.0.0"}}}}' ;;
  inspect) echo '{owner}' ;;
  create) echo '{ID}' ;;
  ps) printf '{ID}\tqwark-demo\trunning\tUp 1 second\n' ;;
  start|stop|rm) echo ok ;;
  *) echo "unexpected: $@" >&2; exit 1 ;;
esac
"#,
                log = log.display(),
            );
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            (script, log)
        }

        fn granted() -> PermissionSet {
            let mut permissions = PermissionSet::default();
            permissions.grant(Permission::ContainerManagement);
            permissions
        }

        #[tokio::test]
        async fn podman_runs_the_owned_container_lifecycle() {
            let (exe, log) = fake_podman(false, "true|demo");
            let runtime = PodmanRuntime::new(exe.to_string_lossy().into_owned());
            let approval = "ap-0123456789abcdef0123456789abcdef";
            let id = runtime
                .create_container(&spec(), &granted(), "demo", approval)
                .await
                .unwrap();
            assert_eq!(id, ID);
            assert_eq!(
                runtime
                    .start_container(&id, &granted(), "demo")
                    .await
                    .unwrap(),
                None
            );
            runtime
                .stop_container(&id, &granted(), "demo")
                .await
                .unwrap();
            runtime
                .remove_container(&id, &granted(), "demo")
                .await
                .unwrap();
            let listed = runtime.list_containers("demo").await.unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].state, "running");
            let calls = std::fs::read_to_string(log).unwrap();
            assert!(calls.contains("--network=none"));
            assert!(calls.contains("--cap-drop=ALL"));
            assert!(calls.contains("rm "));
            assert!(!calls.contains("--force"));
        }

        #[tokio::test]
        async fn podman_refuses_containers_owned_by_another_component() {
            let (exe, _) = fake_podman(false, "true|other");
            let runtime = PodmanRuntime::new(exe.to_string_lossy().into_owned());
            let error = runtime
                .stop_container(ID, &granted(), "demo")
                .await
                .unwrap_err();
            assert!(matches!(error, RuntimeError::NotOwned));
        }

        #[tokio::test]
        async fn podman_requires_the_container_permission() {
            let (exe, _) = fake_podman(false, "true|demo");
            let runtime = PodmanRuntime::new(exe.to_string_lossy().into_owned());
            let error = runtime
                .start_container(ID, &PermissionSet::default(), "demo")
                .await
                .unwrap_err();
            assert!(matches!(error, RuntimeError::PermissionDenied(_)));
        }

        #[tokio::test]
        async fn podman_rejects_remote_engines() {
            let (exe, log) = fake_podman(true, "true|demo");
            let runtime = PodmanRuntime::new(exe.to_string_lossy().into_owned());
            let health = runtime.health().await.unwrap();
            assert_eq!(health.health, RuntimeHealth::Unavailable);
            assert!(
                runtime
                    .stop_container(ID, &granted(), "demo")
                    .await
                    .is_err()
            );
            let calls = std::fs::read_to_string(log).unwrap();
            assert!(!calls.contains("stop "));
        }

        #[tokio::test]
        async fn podman_does_not_create_inference_containers() {
            let runtime = PodmanRuntime::new("/nonexistent/podman");
            let error = runtime
                .create_inference_container(
                    &inference_profile(),
                    Path::new("/tmp/model.gguf"),
                    &granted(),
                    "demo",
                    "ap-0123456789abcdef0123456789abcdef",
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                RuntimeError::NotImplemented(RuntimeKind::Podman)
            ));
        }
    }
}
