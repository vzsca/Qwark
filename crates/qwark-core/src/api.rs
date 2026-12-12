use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, State},
    http::{HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use tokio::{
    io::AsyncWriteExt,
    sync::{RwLock, Semaphore, watch},
};
use uuid::Uuid;

const MAX_MODEL_UPLOAD_BYTES: usize = 64 * 1024 * 1024 * 1024;
const MAX_CONCURRENT_MODEL_UPLOADS: usize = 2;
const MAX_MODEL_NAME_BYTES: usize = 256;
const MAX_MODEL_LICENSE_BYTES: usize = 16 * 1024;
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::{
    approval::ApprovalQueue,
    audit::AuditLog,
    backup::BackupManager,
    chat::{ChatError, ChatService, ChatStreamEvent},
    controller::{ControllerError, RuntimeController},
    host_monitor::{HostResourceProvider, HostResourceSnapshot, SystemHostResourceProvider},
    local_auth::{AuthCredentials, AuthError, LocalAuth},
    manifest::{ComponentManifest, INFERENCE_COMPONENT_ID, Permission},
    model_manager::ModelManager,
    permission_store::PermissionStore,
    registry::Registry,
    resource_manager::{ResourceManager, ResourceVector},
    runtime::{ContainerRuntimeAdapter, ContainerSummary, DockerRuntime, RuntimeInfo},
    runtime_config::RuntimeConfig,
    runtime_manager::RuntimeManager,
    storage::{AppPaths, AppStorage, Conversation, ModelRecord},
};

#[derive(Clone)]
pub struct ApiState {
    registry: Arc<RwLock<Registry>>,
    registry_root: Option<PathBuf>,
    registry_monitor_started: Arc<AtomicBool>,
    permissions: Option<Arc<PermissionStore>>,
    host_resources: Arc<dyn HostResourceProvider>,
    host_resource_cache: Arc<RwLock<Option<HostResourceSnapshot>>>,
    host_resource_monitor_started: Arc<AtomicBool>,
    runtime: Arc<RuntimeManager>,
    storage: Option<AppStorage>,
    local_auth: Option<Arc<LocalAuth>>,
    controller: Option<Arc<RuntimeController>>,
    model_manager: Option<Arc<ModelManager>>,
    chat: Option<Arc<ChatService>>,
    active_chat_requests: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    chat_generation_slots: Arc<Semaphore>,
    model_upload_slots: Arc<Semaphore>,
    api_port: u16,
    inference_image: Option<String>,
    backup_manager: Option<Arc<BackupManager>>,
}

impl ApiState {
    pub fn new(registry: Registry) -> Self {
        Self::with_providers(
            registry,
            SystemHostResourceProvider,
            RuntimeManager::default(),
        )
    }

    pub fn with_runtime_config(registry: Registry, config: RuntimeConfig) -> Self {
        let inference_image = config.inference_image.clone();
        Self::with_providers(
            registry,
            SystemHostResourceProvider,
            RuntimeManager::from_config(config),
        )
        .with_inference_image(inference_image)
    }

    pub fn with_runtime_config_and_component_root(
        registry: Registry,
        config: RuntimeConfig,
        component_root: PathBuf,
    ) -> Self {
        let mut state = Self::with_runtime_config(registry, config);
        state.registry_root = Some(component_root);
        state
    }

    pub fn with_runtime_config_and_component_root_and_permissions(
        registry: Registry,
        config: RuntimeConfig,
        component_root: PathBuf,
        permissions: Arc<PermissionStore>,
    ) -> Self {
        let mut state =
            Self::with_runtime_config_and_component_root(registry, config, component_root);
        state.permissions = Some(permissions);
        state
    }

    pub fn with_host_resources(
        registry: Registry,
        host_resources: impl HostResourceProvider + 'static,
    ) -> Self {
        Self::with_providers(registry, host_resources, RuntimeManager::default())
    }

    fn with_providers(
        registry: Registry,
        host_resources: impl HostResourceProvider + 'static,
        runtime: RuntimeManager,
    ) -> Self {
        Self {
            registry: Arc::new(RwLock::new(registry)),
            registry_root: None,
            registry_monitor_started: Arc::new(AtomicBool::new(false)),
            permissions: None,
            host_resources: Arc::new(host_resources),
            host_resource_cache: Arc::new(RwLock::new(None)),
            host_resource_monitor_started: Arc::new(AtomicBool::new(false)),
            runtime: Arc::new(runtime),
            storage: None,
            local_auth: None,
            controller: None,
            model_manager: None,
            chat: None,
            active_chat_requests: Arc::new(Mutex::new(HashMap::new())),
            chat_generation_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CHAT_GENERATIONS)),
            model_upload_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_MODEL_UPLOADS)),
            api_port: 4317,
            inference_image: None,
            backup_manager: None,
        }
    }

    pub fn with_api_port(mut self, port: u16) -> Self {
        self.api_port = port;
        self
    }

    pub fn with_inference_image(mut self, image: Option<String>) -> Self {
        self.inference_image = image;
        self
    }

    pub fn with_storage(mut self, storage: AppStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn with_local_auth(mut self, auth: Arc<LocalAuth>) -> Self {
        self.local_auth = Some(auth);
        self
    }

    pub fn with_backup_manager(mut self, manager: Arc<BackupManager>) -> Self {
        self.backup_manager = Some(manager);
        self
    }

    async fn components(&self) -> Vec<ComponentManifest> {
        self.registry.read().await.list()
    }

    fn start_registry_monitor(&self) {
        const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
        let Some(root) = self.registry_root.clone() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.registry_monitor_started.swap(true, Ordering::AcqRel) {
            return;
        }

        let registry: Weak<RwLock<Registry>> = Arc::downgrade(&self.registry);
        let permissions = self.permissions.clone();
        handle.spawn(async move {
            loop {
                tokio::time::sleep(REFRESH_INTERVAL).await;
                let Some(registry) = registry.upgrade() else {
                    break;
                };
                let root = root.clone();
                let permissions = permissions.clone();
                let refreshed = tokio::task::spawn_blocking(move || {
                    let mut next = Registry::default();
                    next.register(crate::manifest::inference_component_manifest())
                        .map_err(|error| error.to_string())?;
                    let issues = next
                        .load_directory(&root)
                        .map_err(|error| error.to_string())?;
                    if let Some(permissions) = permissions {
                        permissions
                            .reconcile_components(&next.list())
                            .map_err(|error| error.to_string())?;
                    }
                    Ok::<_, String>((next, issues))
                })
                .await;

                match refreshed {
                    Ok(Ok((next, issues))) => {
                        for issue in issues {
                            tracing::warn!(
                                path = %issue.path.display(),
                                error = %issue.message,
                                "Component manifest skipped during registry refresh"
                            );
                        }
                        *registry.write().await = next;
                    }
                    Ok(Err(error)) => {
                        tracing::error!(%error, "Component registry refresh failed; retaining last known-good registry");
                    }
                    Err(error) => {
                        tracing::error!(%error, "Component registry refresh task failed; retaining last known-good registry");
                    }
                }
            }
        });
    }

    fn start_host_resource_monitor(&self) {
        const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .host_resource_monitor_started
            .swap(true, Ordering::AcqRel)
        {
            return;
        }

        let provider = Arc::clone(&self.host_resources);
        let cache = Arc::downgrade(&self.host_resource_cache);
        handle.spawn(async move {
            while let Some(cache) = cache.upgrade() {
                let provider = Arc::clone(&provider);
                match tokio::task::spawn_blocking(move || provider.snapshot()).await {
                    Ok(snapshot) => *cache.write().await = Some(snapshot),
                    Err(error) => {
                        tracing::warn!(%error, "Host resource snapshot task failed");
                    }
                }
                tokio::time::sleep(REFRESH_INTERVAL).await;
            }
        });
    }

    async fn runtimes(&self) -> Vec<RuntimeInfo> {
        self.runtime.start_monitor();
        self.runtime.snapshot().await
    }
}

static API_CONCURRENCY: Semaphore = Semaphore::const_new(32);
const MAX_CONCURRENT_CHAT_GENERATIONS: usize = 2;

fn ensure_reserved_inference_component(registry: &mut Registry) -> Result<(), String> {
    let builtin = crate::manifest::inference_component_manifest();
    match registry.get(INFERENCE_COMPONENT_ID) {
        Some(existing) if existing == &builtin => Ok(()),
        Some(_) => Err("reserved Core inference component ID is already occupied".into()),
        None => registry
            .register(builtin)
            .map_err(|error| error.to_string()),
    }
}

pub async fn router_with_storage(
    mut registry: Registry,
    config: RuntimeConfig,
    component_root: PathBuf,
    permissions: Arc<PermissionStore>,
    storage: AppStorage,
    app_paths: AppPaths,
    local_auth: Arc<LocalAuth>,
) -> Result<Router, String> {
    ensure_reserved_inference_component(&mut registry)?;
    permissions
        .reconcile_components(&registry.list())
        .map_err(|error| error.to_string())?;
    if !permissions
        .permission_set_for(INFERENCE_COMPONENT_ID)
        .map_err(|error| error.to_string())?
        .allows(&Permission::ContainerManagement)
    {
        permissions
            .approve(INFERENCE_COMPONENT_ID, Permission::ContainerManagement)
            .map_err(|error| error.to_string())?;
    }

    let inference_image = config.inference_image.clone();
    let audit = AuditLog::open(app_paths.logs.join("audit.jsonl"))
        .map_err(|error| format!("could not initialize runtime audit log: {error}"))?;
    let approvals = Arc::new(ApprovalQueue::new(audit.clone()));
    let host = SystemHostResourceProvider.snapshot();
    let available_memory = if host.memory_available_bytes > 0 {
        host.memory_available_bytes
            .min(host.memory_total_bytes.max(1))
    } else {
        host.memory_total_bytes.max(1)
    };
    let capacity = ResourceVector {
        // Leave CPU and memory headroom for the OS, UI and always-on Core.
        cpu_millis: (host.cpu_logical_threads.max(1) as u64)
            .saturating_mul(750)
            .min(1_000_000),
        memory_bytes: available_memory
            .saturating_mul(3)
            .checked_div(4)
            .unwrap_or(1)
            .clamp(1, 1_u64 << 50),
        storage_bytes: host
            .disks
            .iter()
            .map(|disk| disk.available_bytes)
            .max()
            .unwrap_or(1)
            .clamp(1, 1_u64 << 60),
        pids: 4_096,
        gpu_memory_bytes: 0,
    };
    let resources = Arc::new(
        ResourceManager::new(capacity)
            .map_err(|error| format!("could not initialize resource accounting: {error}"))?,
    );
    let docker = match config.docker_executable.as_ref() {
        Some(path) => DockerRuntime::new(path.to_string_lossy().into_owned()),
        None => DockerRuntime::default(),
    };
    let runtime: Arc<dyn ContainerRuntimeAdapter> = Arc::new(docker);
    let controller = Arc::new(
        RuntimeController::new(
            runtime,
            Arc::clone(&permissions),
            approvals,
            audit,
            resources,
        )
        .with_storage(storage.clone()),
    );
    controller
        .reconcile_managed_containers()
        .await
        .map_err(|error| {
            format!("could not reconcile managed containers after startup: {error}")
        })?;
    let backup_manager = Arc::new(BackupManager::new(app_paths.clone()));
    let model_manager = Arc::new(ModelManager::new(app_paths, storage.clone()));
    let cleanup_manager = Arc::clone(&model_manager);
    match tokio::task::spawn_blocking(move || cleanup_manager.cleanup_staged_uploads()).await {
        Ok(Ok(removed)) if removed > 0 => {
            tracing::info!(removed, "Removed abandoned GGUF upload staging files");
        }
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "Could not clean abandoned GGUF upload staging files");
        }
        Err(error) => {
            tracing::warn!(%error, "GGUF staging cleanup task failed");
        }
    }
    let deletion_cleanup_manager = Arc::clone(&model_manager);
    let recovered =
        tokio::task::spawn_blocking(move || deletion_cleanup_manager.cleanup_stale_deletions())
            .await
            .map_err(|error| format!("model removal recovery task failed: {error}"))?
            .map_err(|error| format!("could not recover interrupted model removals: {error}"))?;
    if recovered > 0 {
        tracing::info!(recovered, "Recovered interrupted model removals");
    }
    let chat = Arc::new(ChatService::with_managed_inference(
        storage.clone(),
        Arc::clone(&controller),
    ));

    let mut state = ApiState::with_runtime_config_and_component_root_and_permissions(
        registry,
        config,
        component_root,
        permissions,
    )
    .with_storage(storage)
    .with_local_auth(local_auth)
    .with_backup_manager(backup_manager);
    state.controller = Some(controller);
    state.model_manager = Some(model_manager);
    state.chat = Some(chat);
    let port = std::env::var("QWARK_API_PORT")
        .ok()
        .map(|value| value.parse::<u16>())
        .transpose()
        .map_err(|error| format!("QWARK_API_PORT must be a valid TCP port: {error}"))?
        .filter(|value| *value > 0)
        .unwrap_or(4317);
    Ok(router_with_state(
        state
            .with_api_port(port)
            .with_inference_image(inference_image),
    ))
}

pub fn router(registry: Registry) -> Router {
    router_with_state(ApiState::new(registry))
}

pub fn router_with_runtime_config(registry: Registry, config: RuntimeConfig) -> Router {
    router_with_state(ApiState::with_runtime_config(registry, config))
}

pub fn router_with_runtime_config_and_component_root(
    registry: Registry,
    config: RuntimeConfig,
    component_root: PathBuf,
) -> Router {
    router_with_state(ApiState::with_runtime_config_and_component_root(
        registry,
        config,
        component_root,
    ))
}

pub fn router_with_runtime_config_and_component_root_and_permissions(
    registry: Registry,
    config: RuntimeConfig,
    component_root: PathBuf,
    permissions: Arc<PermissionStore>,
) -> Router {
    router_with_state(
        ApiState::with_runtime_config_and_component_root_and_permissions(
            registry,
            config,
            component_root,
            permissions,
        ),
    )
}

mod ui_pages;

fn router_with_state(state: ApiState) -> Router {
    state.runtime.start_monitor();
    state.start_registry_monitor();
    state.start_host_resource_monitor();
    Router::new()
        .route("/", get(ui_chat))
        .route("/models", get(ui_models))
        .route("/status", get(ui_status))
        .route("/skills-tools", get(ui_skills_tools))
        .route("/chat/{conversation_id}", get(ui_chat_conversation))
        .route("/assets/{*path}", get(ui_asset))
        .merge(ui_pages::router())
        .route("/healthz", get(health))
        .route("/v1/auth/status", get(auth_status))
        .route("/v1/auth/register", post(auth_register))
        .route("/v1/auth/login", post(auth_login))
        .route("/v1/auth/me", get(auth_me))
        .route("/v1/auth/2fa/status", get(auth_two_factor_status))
        .route("/v1/auth/2fa/setup", post(auth_two_factor_setup))
        .route("/v1/auth/2fa/enable", post(auth_two_factor_enable))
        .route("/v1/auth/2fa/disable", post(auth_two_factor_disable))
        .route("/v1/backups", get(list_backups).post(create_backup))
        .route("/v1/backups/{backup_id}/verify", post(verify_backup))
        .route("/v1/auth/logout", post(auth_logout))
        .route("/v1/components", get(list_components))
        .route("/v1/models", get(list_models))
        .route(
            "/v1/models/import",
            post(import_model).layer(DefaultBodyLimit::max(MAX_MODEL_UPLOAD_BYTES)),
        )
        .route("/v1/models/{model_id}/container", get(model_container))
        .route("/v1/host/resources", get(host_resources))
        .route("/v1/runtimes", get(runtime_status))
        .route("/v1/inference/requests", post(request_inference_create))
        .route("/v1/approvals", get(list_approvals))
        .route("/v1/approvals/{approval_id}/approve", post(approve_action))
        .route("/v1/approvals/{approval_id}/deny", post(deny_action))
        .route(
            "/v1/inference/requests/{approval_id}/execute",
            post(execute_inference_create),
        )
        .route(
            "/v1/inference/containers/{container_id}/start/requests",
            post(request_inference_start),
        )
        .route("/v1/inference/containers", get(list_inference_containers))
        .route(
            "/v1/inference/containers/{container_id}/start/execute",
            post(execute_inference_start),
        )
        .route(
            "/v1/inference/containers/{container_id}/stop/requests",
            post(request_inference_stop),
        )
        .route(
            "/v1/inference/containers/{container_id}/stop/execute",
            post(execute_inference_stop),
        )
        .route(
            "/v1/inference/containers/{container_id}/remove/requests",
            post(request_inference_remove),
        )
        .route(
            "/v1/inference/containers/{container_id}/remove/execute",
            post(execute_inference_remove),
        )
        .route(
            "/v1/conversations",
            get(list_conversations).post(create_conversation),
        )
        .route(
            "/v1/conversations/{conversation_id}",
            get(get_conversation)
                .put(rename_conversation)
                .delete(delete_conversation),
        )
        .route(
            "/v1/conversations/{conversation_id}/messages",
            post(send_message),
        )
        .route(
            "/v1/chat/requests/{request_id}",
            axum::routing::delete(cancel_chat_request),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            protect_local_api,
        ))
        .with_state(state)
}

fn is_local_authority(authority: &str, port: u16) -> bool {
    let authority = authority.to_ascii_lowercase();
    for host in ["localhost", "127.0.0.1", "[::1]"] {
        if authority == host && port == 80 {
            return true;
        }
        if let Some(value) = authority.strip_prefix(&format!("{host}:"))
            && value.parse::<u16>().ok() == Some(port)
        {
            return true;
        }
    }
    false
}

async fn protect_local_api(
    State(state): State<ApiState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let host_is_local = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| is_local_authority(host, state.api_port));
    let origin_is_local = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|origin| {
            origin
                .strip_prefix("http://")
                .is_some_and(|authority| is_local_authority(authority, state.api_port))
        });

    if !host_is_local || !origin_is_local {
        return StatusCode::FORBIDDEN.into_response();
    }

    let path = request.uri().path();
    let is_public_asset = is_ui_path(path);
    let is_health = path == "/healthz";
    let is_public_auth = matches!(
        path,
        "/v1/auth/status" | "/v1/auth/register" | "/v1/auth/login"
    );
    if !is_public_asset && !is_health && !is_public_auth {
        let Some(auth) = &state.local_auth else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let token = session_cookie(request.headers())
            .unwrap_or_default()
            .to_owned();
        let is_safe_method = matches!(request.method().as_str(), "GET" | "HEAD" | "OPTIONS");
        let csrf = if is_safe_method {
            None
        } else {
            request
                .headers()
                .get("x-qwark-csrf")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let csrf_missing = csrf.is_none();
        let auth = Arc::clone(auth);
        let valid = tokio::task::spawn_blocking(move || auth.validate(&token, csrf.as_deref()))
            .await
            .unwrap_or(false);
        if !valid || (!is_safe_method && csrf_missing) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }

    let Ok(_permit) = API_CONCURRENCY.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let path = request.uri().path();
    let request_timeout = request_timeout_for_path(path);
    match tokio::time::timeout(request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

fn request_timeout_for_path(path: &str) -> Duration {
    if path.starts_with("/v1/backups") || path == "/v1/models/import" {
        // Model imports include the full upload, managed copy, and SHA-256 pass.
        Duration::from_secs(30 * 60)
    } else if path.contains("/messages") || path.ends_with("/start/execute") {
        Duration::from_secs(5 * 60 + 30)
    } else if path.ends_with("/execute") {
        Duration::from_secs(75)
    } else {
        Duration::from_secs(10)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountRequest {
    username: String,
    #[serde(default)]
    display_name: String,
    password: String,
    #[serde(default)]
    two_factor_code: Option<String>,
    #[serde(default)]
    bootstrap_token: Option<String>,
}

#[derive(serde::Serialize)]
struct AuthStatus {
    setup_required: bool,
    two_factor_enabled: bool,
}

#[derive(serde::Serialize)]
struct AuthResponse {
    username: String,
    display_name: String,
    csrf_token: String,
    expires_in_seconds: u64,
}

fn session_cookie(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find_map(|(name, value)| (name == "qwark_session").then_some(value))
}

fn set_session_cookie(response: &mut Response, token: &str, max_age: i64) {
    if let Ok(value) = HeaderValue::from_str(&format!(
        "qwark_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age}"
    )) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
}

fn auth_error_status(error: &AuthError) -> StatusCode {
    match error {
        AuthError::AlreadyConfigured | AuthError::NotConfigured => StatusCode::CONFLICT,
        AuthError::InvalidInput => StatusCode::BAD_REQUEST,
        AuthError::InvalidCredentials | AuthError::InvalidBootstrapToken => {
            StatusCode::UNAUTHORIZED
        }
        AuthError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        AuthError::TwoFactorRequired | AuthError::InvalidTwoFactor => StatusCode::UNAUTHORIZED,
        AuthError::TwoFactorAlreadyEnabled => StatusCode::CONFLICT,
        AuthError::Database(_) | AuthError::Random | AuthError::Crypto | AuthError::Unavailable => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

fn credentials_response(credentials: AuthCredentials, status: StatusCode) -> Response {
    let payload = AuthResponse {
        username: credentials.username,
        display_name: credentials.display_name,
        csrf_token: credentials.csrf_token,
        expires_in_seconds: credentials.expires_in_seconds,
    };
    let mut response = (status, Json(payload)).into_response();
    set_session_cookie(
        &mut response,
        &credentials.token,
        credentials.expires_in_seconds as i64,
    );
    response
}

async fn auth_status(State(state): State<ApiState>) -> Result<Json<AuthStatus>, StatusCode> {
    let auth = state.local_auth.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let setup_required = auth
        .setup_required()
        .map_err(|error| auth_error_status(&error))?;
    let two_factor_enabled = auth
        .two_factor_enabled()
        .map_err(|error| auth_error_status(&error))?;
    Ok(Json(AuthStatus {
        setup_required,
        two_factor_enabled,
    }))
}

async fn auth_register(
    State(state): State<ApiState>,
    Json(request): Json<AccountRequest>,
) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(bootstrap_token) = request.bootstrap_token else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": "invalid_bootstrap_token" })),
        )
            .into_response();
    };
    let username = request.username;
    let display_name = request.display_name;
    let password = request.password;
    match tokio::task::spawn_blocking(move || {
        auth.register_with_bootstrap_token(&bootstrap_token, &username, &display_name, &password)
    })
    .await
    {
        Ok(Ok(credentials)) => credentials_response(credentials, StatusCode::CREATED),
        Ok(Err(AuthError::InvalidBootstrapToken)) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": "invalid_bootstrap_token" })),
        )
            .into_response(),
        Ok(Err(error)) => (auth_error_status(&error), error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn auth_login(
    State(state): State<ApiState>,
    Json(request): Json<AccountRequest>,
) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let username = request.username;
    let password = request.password;
    let two_factor_code = request.two_factor_code;
    match tokio::task::spawn_blocking(move || {
        auth.login(&username, &password, two_factor_code.as_deref())
    })
    .await
    {
        Ok(Ok(credentials)) => credentials_response(credentials, StatusCode::OK),
        Ok(Err(AuthError::TwoFactorRequired)) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": "two_factor_required" })),
        )
            .into_response(),
        Ok(Err(AuthError::InvalidTwoFactor)) => (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "code": "invalid_two_factor" })),
        )
            .into_response(),
        Ok(Err(error)) => (auth_error_status(&error), error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(serde::Serialize)]
struct TwoFactorSetupResponse {
    secret: String,
    provisioning_uri: String,
}

#[derive(serde::Serialize)]
struct RecoveryCodesResponse {
    recovery_codes: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TwoFactorSetupRequest {
    password: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TwoFactorCodeRequest {
    password: String,
    code: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TwoFactorDisableRequest {
    password: String,
    code: String,
}

async fn auth_two_factor_status(State(state): State<ApiState>) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match auth.two_factor_enabled() {
        Ok(enabled) => Json(serde_json::json!({ "enabled": enabled })).into_response(),
        Err(error) => (auth_error_status(&error), error.to_string()).into_response(),
    }
}

async fn auth_two_factor_setup(
    State(state): State<ApiState>,
    Json(request): Json<TwoFactorSetupRequest>,
) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let password = request.password;
    match tokio::task::spawn_blocking(move || auth.begin_two_factor_setup(&password)).await {
        Ok(Ok((secret, provisioning_uri))) => Json(TwoFactorSetupResponse {
            secret,
            provisioning_uri,
        })
        .into_response(),
        Ok(Err(error)) => (auth_error_status(&error), error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn auth_two_factor_enable(
    State(state): State<ApiState>,
    Json(request): Json<TwoFactorCodeRequest>,
) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let password = request.password;
    let code = request.code;
    match tokio::task::spawn_blocking(move || auth.confirm_two_factor_setup(&password, &code)).await
    {
        Ok(Ok(recovery_codes)) => Json(RecoveryCodesResponse { recovery_codes }).into_response(),
        Ok(Err(error)) => (auth_error_status(&error), error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn auth_two_factor_disable(
    State(state): State<ApiState>,
    Json(request): Json<TwoFactorDisableRequest>,
) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let password = request.password;
    let code = request.code;
    match tokio::task::spawn_blocking(move || auth.disable_two_factor(&password, &code)).await {
        Ok(Ok(())) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            if let Ok(value) = HeaderValue::from_str(
                "qwark_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0",
            ) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Ok(Err(error)) => (auth_error_status(&error), error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn list_backups(State(state): State<ApiState>) -> Response {
    let Some(manager) = state.backup_manager else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::task::spawn_blocking(move || manager.list()).await {
        Ok(Ok(backups)) => Json(backups).into_response(),
        Ok(Err(error)) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn create_backup(State(state): State<ApiState>) -> Response {
    let Some(manager) = state.backup_manager else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::task::spawn_blocking(move || manager.create()).await {
        Ok(Ok(backup)) => (StatusCode::CREATED, Json(backup)).into_response(),
        Ok(Err(error)) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn verify_backup(State(state): State<ApiState>, Path(backup_id): Path<String>) -> Response {
    let Some(manager) = state.backup_manager else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match tokio::task::spawn_blocking(move || manager.verify(&backup_id)).await {
        Ok(Ok(backup)) => Json(backup).into_response(),
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn auth_me(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<crate::local_auth::AuthIdentity>, StatusCode> {
    let auth = state.local_auth.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let token = session_cookie(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    auth.identity(token)
        .map(Json)
        .map_err(|error| auth_error_status(&error))
}

async fn auth_logout(State(state): State<ApiState>, headers: axum::http::HeaderMap) -> Response {
    let Some(auth) = state.local_auth else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(token) = session_cookie(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !auth.revoke(token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) =
        HeaderValue::from_str("qwark_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum InferenceResourcePreset {
    Compact,
    #[default]
    Balanced,
    Performance,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InferenceCreateRequest {
    model_id: String,
    #[serde(default)]
    preset: InferenceResourcePreset,
}

fn core_inference_profile(
    image: &str,
    preset: InferenceResourcePreset,
) -> crate::workload::WorkloadProfile {
    let (cpu_millis, memory_bytes, pids_limit) = match preset {
        InferenceResourcePreset::Compact => (1_000, 2 * 1024 * 1024 * 1024, 96),
        InferenceResourcePreset::Balanced => (2_000, 4 * 1024 * 1024 * 1024, 128),
        InferenceResourcePreset::Performance => (4_000, 8 * 1024 * 1024 * 1024, 256),
    };
    crate::workload::WorkloadProfile {
        kind: crate::workload::WorkloadKind::Inference,
        image: image.to_owned(),
        mounts: vec![crate::workload::DataMount {
            source: crate::workload::DataSource::ModelArtifacts,
            source_id: "managed-models".into(),
            access: crate::workload::MountAccess::ReadOnly,
            container_target: "/model.gguf".into(),
        }],
        cpu_millis,
        memory_bytes,
        pids_limit,
        read_only_rootfs: true,
        no_new_privileges: true,
        privileged: false,
        published_ports: Vec::new(),
        host_network: false,
    }
}

#[derive(serde::Deserialize)]
struct InferenceStartRequest {
    approval_id: String,
}

#[derive(serde::Deserialize)]
struct ConversationCreateRequest {
    title: String,
}

#[derive(serde::Deserialize)]
struct SendMessageRequest {
    model_id: String,
    content: String,
}

fn controller_status(error: &ControllerError) -> StatusCode {
    match error {
        ControllerError::PermissionNotGranted => StatusCode::FORBIDDEN,
        ControllerError::ApprovalUnavailable | ControllerError::ApprovalMismatch => {
            StatusCode::CONFLICT
        }
        ControllerError::Resource(_) => StatusCode::INSUFFICIENT_STORAGE,
        ControllerError::ModelManager(_) => StatusCode::NOT_FOUND,
        ControllerError::ModelManagerTask(_)
        | ControllerError::AuditTask(_)
        | ControllerError::Audit(_)
        | ControllerError::PermissionStore(_)
        | ControllerError::ResourceLeaseLockPoisoned
        | ControllerError::InferenceEndpointLockPoisoned => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    }
}

async fn request_inference_create(
    State(state): State<ApiState>,
    Json(request): Json<InferenceCreateRequest>,
) -> Result<Json<crate::approval::PendingApproval>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let model_manager = state.model_manager.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let image = state
        .inference_image
        .as_deref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let profile = core_inference_profile(image, request.preset);
    let approval = controller
        .request_inference_create(
            INFERENCE_COMPONENT_ID,
            &profile,
            &request.model_id,
            &model_manager,
            5 * 60 * 1000,
        )
        .map_err(|error| controller_status(&error))?;
    Ok(Json(approval))
}

#[derive(serde::Deserialize)]
struct ApprovalDecisionRequest {
    confirmation_code: String,
}

async fn list_approvals(
    State(state): State<ApiState>,
) -> Result<Json<Vec<crate::approval::PendingApproval>>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    controller
        .list_pending_approvals()
        .map(Json)
        .map_err(|error| controller_status(&error))
}

fn operator_actor(state: &ApiState, headers: &axum::http::HeaderMap) -> Result<String, StatusCode> {
    let auth = state.local_auth.as_ref().ok_or(StatusCode::UNAUTHORIZED)?;
    let token = session_cookie(headers).ok_or(StatusCode::UNAUTHORIZED)?;
    auth.actor_id(token).ok_or(StatusCode::UNAUTHORIZED)
}

async fn approve_action(
    State(state): State<ApiState>,
    Path(approval_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(request): Json<ApprovalDecisionRequest>,
) -> StatusCode {
    let actor = match operator_actor(&state, &headers) {
        Ok(actor) => actor,
        Err(status) => return status,
    };
    let Some(controller) = state.controller else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match controller.approve(&approval_id, &actor, &request.confirmation_code) {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::CONFLICT,
        Err(error) => controller_status(&error),
    }
}

async fn deny_action(
    State(state): State<ApiState>,
    Path(approval_id): Path<String>,
    headers: axum::http::HeaderMap,
) -> StatusCode {
    let actor = match operator_actor(&state, &headers) {
        Ok(actor) => actor,
        Err(status) => return status,
    };
    let Some(controller) = state.controller else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match controller.deny(&approval_id, &actor) {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::CONFLICT,
        Err(error) => controller_status(&error),
    }
}

async fn execute_inference_create(
    State(state): State<ApiState>,
    Path(approval_id): Path<String>,
    Json(request): Json<InferenceCreateRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let model_manager = state.model_manager.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let model_manager = (*model_manager).clone();
    let image = state
        .inference_image
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let profile = core_inference_profile(&image, request.preset);
    let model_id = request.model_id;
    let task = tokio::spawn(async move {
        controller
            .execute_inference_create(
                &approval_id,
                INFERENCE_COMPONENT_ID,
                &profile,
                &model_id,
                model_manager,
            )
            .await
    });
    let result = task
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| controller_status(&error))?;
    Ok(Json(serde_json::json!({
        "container_id": result.value,
        "audit_warning": result.audit_warning
    })))
}

async fn request_inference_start(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
) -> Result<Json<crate::approval::PendingApproval>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval = controller
        .request_start(INFERENCE_COMPONENT_ID, &container_id, 5 * 60 * 1000)
        .map_err(|error| controller_status(&error))?;
    Ok(Json(approval))
}

async fn execute_inference_start(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
    Json(request): Json<InferenceStartRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval_id = request.approval_id;
    let task = tokio::spawn(async move {
        controller
            .execute_start(&approval_id, INFERENCE_COMPONENT_ID, &container_id)
            .await
    });
    let result = task
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| controller_status(&error))?;
    Ok(Json(serde_json::json!({
        "started": true,
        "audit_warning": result.audit_warning
    })))
}

async fn list_inference_containers(
    State(state): State<ApiState>,
) -> Result<Json<Vec<ContainerSummary>>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let containers = controller
        .list_containers(INFERENCE_COMPONENT_ID)
        .await
        .map_err(|error| controller_status(&error))?;
    Ok(Json(containers))
}

async fn request_inference_stop(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
) -> Result<Json<crate::approval::PendingApproval>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval = controller
        .request_stop(INFERENCE_COMPONENT_ID, &container_id, 5 * 60 * 1000)
        .map_err(|error| controller_status(&error))?;
    Ok(Json(approval))
}

async fn execute_inference_stop(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
    Json(request): Json<InferenceStartRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval_id = request.approval_id;
    let task = tokio::spawn(async move {
        controller
            .execute_stop(&approval_id, INFERENCE_COMPONENT_ID, &container_id)
            .await
    });
    let result = task
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| controller_status(&error))?;
    Ok(Json(serde_json::json!({
        "stopped": true,
        "audit_warning": result.audit_warning
    })))
}

async fn request_inference_remove(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
) -> Result<Json<crate::approval::PendingApproval>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval = controller
        .request_remove(INFERENCE_COMPONENT_ID, &container_id, 5 * 60 * 1000)
        .map_err(|error| controller_status(&error))?;
    Ok(Json(approval))
}

async fn execute_inference_remove(
    State(state): State<ApiState>,
    Path(container_id): Path<String>,
    Json(request): Json<InferenceStartRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let approval_id = request.approval_id;
    let task = tokio::spawn(async move {
        controller
            .execute_remove(&approval_id, INFERENCE_COMPONENT_ID, &container_id)
            .await
    });
    let result = task
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| controller_status(&error))?;
    Ok(Json(serde_json::json!({
        "removed": true,
        "audit_warning": result.audit_warning
    })))
}

async fn create_conversation(
    State(state): State<ApiState>,
    Json(request): Json<ConversationCreateRequest>,
) -> Result<(StatusCode, Json<Conversation>), StatusCode> {
    let chat = state.chat.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let conversation =
        tokio::task::spawn_blocking(move || chat.create_conversation(&request.title))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((StatusCode::CREATED, Json(conversation)))
}

async fn list_conversations(
    State(state): State<ApiState>,
) -> Result<Json<Vec<Conversation>>, StatusCode> {
    let chat = state.chat.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let conversations = tokio::task::spawn_blocking(move || chat.list_conversations())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(conversations))
}

async fn get_conversation(
    State(state): State<ApiState>,
    Path(conversation_id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let chat = state.chat.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let result = tokio::task::spawn_blocking(move || chat.get_conversation(&conversation_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match result {
        Some((conversation, messages)) => Ok(Json(serde_json::json!({
            "conversation": conversation,
            "messages": messages
        }))),
        None => Err(StatusCode::NOT_FOUND),
    }
}

async fn rename_conversation(
    State(state): State<ApiState>,
    Path(conversation_id): Path<String>,
    Json(request): Json<ConversationCreateRequest>,
) -> StatusCode {
    let Some(chat) = state.chat else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match tokio::task::spawn_blocking(move || {
        chat.rename_conversation(&conversation_id, &request.title)
    })
    .await
    {
        Ok(Ok(true)) => StatusCode::NO_CONTENT,
        Ok(Ok(false)) => StatusCode::NOT_FOUND,
        Ok(Err(_)) => StatusCode::BAD_REQUEST,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn delete_conversation(
    State(state): State<ApiState>,
    Path(conversation_id): Path<String>,
) -> StatusCode {
    let Some(chat) = state.chat else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match tokio::task::spawn_blocking(move || chat.delete_conversation(&conversation_id)).await {
        Ok(Ok(true)) => StatusCode::NO_CONTENT,
        Ok(Ok(false)) => StatusCode::NOT_FOUND,
        Ok(Err(_)) | Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

struct ActiveChatRequestGuard {
    requests: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    request_id: String,
}

impl Drop for ActiveChatRequestGuard {
    fn drop(&mut self) {
        if let Ok(mut requests) = self.requests.lock() {
            requests.remove(&self.request_id);
        }
    }
}

async fn send_message(
    State(state): State<ApiState>,
    Path(conversation_id): Path<String>,
    Json(request): Json<SendMessageRequest>,
) -> Result<Response, StatusCode> {
    if request.content.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if request.content.len() > 12 * 1024 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if request.model_id.is_empty() || request.model_id.len() > 128 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let chat = state.chat.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let generation_permit = Arc::clone(&state.chat_generation_slots)
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let request_id = uuid::Uuid::new_v4().simple().to_string();
    let (events_tx, events_rx) = tokio::sync::mpsc::channel(32);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    state
        .active_chat_requests
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .insert(request_id.clone(), cancel_tx);

    let request_guard = ActiveChatRequestGuard {
        requests: Arc::clone(&state.active_chat_requests),
        request_id: request_id.clone(),
    };
    tokio::spawn(async move {
        let _request_guard = request_guard;
        let _generation_permit = generation_permit;
        if let Err(error) = chat
            .send_message_with_events(
                &conversation_id,
                &request.model_id,
                &request.content,
                Some(events_tx.clone()),
                Some(cancel_rx),
            )
            .await
            && !matches!(error, ChatError::Cancelled)
        {
            let message = match error {
                ChatError::ConversationNotFound(_) => "Conversation not found",
                ChatError::ModelNotFound(_) => "Model not found",
                ChatError::Backend(_) => "Local inference failed",
                ChatError::Storage(_) | ChatError::Worker(_) => "Chat storage failed",
                ChatError::Cancelled => "Generation cancelled",
            };
            let _ = events_tx
                .send(ChatStreamEvent::Error {
                    message: message.into(),
                })
                .await;
        }
    });

    let stream = ReceiverStream::new(events_rx).map(|event| {
        let payload = serde_json::to_string(&event).unwrap_or_else(|_| "{}".into());
        Ok::<_, std::convert::Infallible>(Event::default().data(payload))
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    response.headers_mut().insert(
        "x-qwark-request-id",
        HeaderValue::from_str(&request_id).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    Ok(response)
}

async fn cancel_chat_request(
    State(state): State<ApiState>,
    Path(request_id): Path<String>,
) -> StatusCode {
    let requests = match state.active_chat_requests.lock() {
        Ok(requests) => requests,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR,
    };
    match requests.get(&request_id) {
        Some(cancellation) if cancellation.send(true).is_ok() => StatusCode::ACCEPTED,
        Some(_) => StatusCode::CONFLICT,
        None => StatusCode::NOT_FOUND,
    }
}

async fn ui_chat() -> Html<String> {
    render_ui("chat", "Chat", None)
}

async fn ui_chat_conversation(Path(conversation_id): Path<String>) -> Response {
    if Uuid::parse_str(&conversation_id).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    render_ui("chat", "Chat", Some(&conversation_id)).into_response()
}

async fn ui_models() -> Html<String> {
    render_ui("models", "Models", None)
}

async fn ui_status() -> Html<String> {
    render_ui("status", "Qwark Health", None)
}

async fn ui_skills_tools() -> Redirect {
    Redirect::permanent("/skills")
}

fn render_ui(page: &str, title: &str, conversation_id: Option<&str>) -> Html<String> {
    let fragment_path = format!("pages/{page}.html");
    let stylesheet = format!("/assets/css/{page}.css");
    let fragment = UI_ASSETS
        .iter()
        .find(|(name, _, _)| *name == fragment_path)
        .map(|(_, _, body)| *body)
        .unwrap_or("");
    let document = include_str!("../../../ui/index.html")
        .replace("{{PAGE_TITLE}}", title)
        .replace("{{PAGE}}", page)
        .replace("{{CONVERSATION_ID}}", conversation_id.unwrap_or(""))
        .replace("{{PAGE_CONTENT}}", fragment)
        .replace("{{PAGE_STYLESHEET}}", &stylesheet);
    Html(document)
}

/// Static workspace files, embedded at build time. One entry per page: its HTML
/// fragment, its stylesheet and its module, plus the shared modules.
const UI_ASSETS: &[(&str, &str, &str)] = &[
    (
        "css/base.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/css/base.css"),
    ),
    (
        "css/chat.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/css/chat.css"),
    ),
    (
        "css/models.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/css/models.css"),
    ),
    (
        "css/skills-tools.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/css/skills-tools.css"),
    ),
    (
        "css/status.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/css/status.css"),
    ),
    (
        "js/approval.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/approval.js"),
    ),
    (
        "js/auth.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/auth.js"),
    ),
    (
        "js/core.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/core.js"),
    ),
    (
        "js/main.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/main.js"),
    ),
    (
        "js/model-control.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/model-control.js"),
    ),
    (
        "js/navigation-state.mjs",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/navigation-state.mjs"),
    ),
    (
        "js/sse.mjs",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/sse.mjs"),
    ),
    (
        "js/pages/chat.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/chat.js"),
    ),
    (
        "js/pages/models.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/models.js"),
    ),
    (
        "js/pages/skills-tools.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/skills-tools.js"),
    ),
    (
        "js/pages/status.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/status.js"),
    ),
    (
        "js/sidebar.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/sidebar.js"),
    ),
    (
        "js/system.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/system.js"),
    ),
    (
        "pages/chat.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/chat.html"),
    ),
    (
        "pages/models.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/models.html"),
    ),
    (
        "pages/skills-tools.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/skills-tools.html"),
    ),
    (
        "pages/status.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/status.html"),
    ),
    (
        "pages/dashboard.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/dashboard.html"),
    ),
    (
        "pages/settings.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/settings.html"),
    ),
    (
        "pages/library.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/library.html"),
    ),
    (
        "pages/skills.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/skills.html"),
    ),
    (
        "pages/tools.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/pages/tools.html"),
    ),
    (
        "pages/dashboard.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/pages/dashboard.css"),
    ),
    (
        "pages/settings.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/pages/settings.css"),
    ),
    (
        "pages/library.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/pages/library.css"),
    ),
    (
        "pages/skills.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/pages/skills.css"),
    ),
    (
        "pages/tools.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/pages/tools.css"),
    ),
    (
        "js/pages/dashboard.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/dashboard.js"),
    ),
    (
        "js/pages/settings.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/settings.js"),
    ),
    (
        "js/pages/library.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/library.js"),
    ),
    (
        "js/pages/skills.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/skills.js"),
    ),
    (
        "js/pages/tools.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/js/pages/tools.js"),
    ),
    (
        "signin/index.html",
        "text/html; charset=utf-8",
        include_str!("../../../ui/signin/index.html"),
    ),
    (
        "signin/signin.css",
        "text/css; charset=utf-8",
        include_str!("../../../ui/signin/signin.css"),
    ),
    (
        "signin/signin.js",
        "text/javascript; charset=utf-8",
        include_str!("../../../ui/signin/signin.js"),
    ),
];

/// Paths that serve the workspace shell or its static files. They carry no user
/// data, so they are reachable before sign-in; everything under `/v1` is not.
fn is_ui_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/signin"
            | "/dashboard"
            | "/models"
            | "/status"
            | "/health"
            | "/skills-tools"
            | "/settings"
            | "/library"
            | "/skills"
            | "/tools"
    ) || path.starts_with("/chat/")
        || path.starts_with("/assets/")
        || path.starts_with("/pages-assets/")
}

async fn ui_asset(Path(path): Path<String>) -> Response {
    match UI_ASSETS.iter().find(|(name, _, _)| *name == path) {
        Some((_, content_type, body)) => {
            ([(header::CONTENT_TYPE, *content_type)], *body).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "qwark",
        "api_version": "v1"
    }))
}

async fn list_components(State(state): State<ApiState>) -> Json<Vec<ComponentManifest>> {
    state.start_registry_monitor();
    Json(state.components().await)
}

async fn import_model(
    State(state): State<ApiState>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<ModelRecord>), StatusCode> {
    let model_manager = state.model_manager.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let _upload_permit = state
        .model_upload_slots
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let temp_path = model_manager
        .staging_path()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let result = async {
        let mut display_name: Option<String> = None;
        let mut license: Option<String> = None;
        let mut uploaded_name: Option<String> = None;
        let mut output: Option<tokio::fs::File> = None;
        let mut total_bytes = 0_u64;
        let mut seen_name = false;
        let mut seen_license = false;
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?
        {
            let field_name = field.name().map(str::to_owned);
            match field_name.as_deref() {
                Some("name") => {
                    if seen_name {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    seen_name = true;
                    display_name =
                        Some(read_bounded_multipart_text(field, MAX_MODEL_NAME_BYTES).await?);
                }
                Some("license") => {
                    if seen_license {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    seen_license = true;
                    license =
                        Some(read_bounded_multipart_text(field, MAX_MODEL_LICENSE_BYTES).await?);
                }
                Some("file") => {
                    if output.is_some() {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    let file_name = field
                        .file_name()
                        .map(str::to_owned)
                        .ok_or(StatusCode::BAD_REQUEST)?;
                    if !std::path::Path::new(&file_name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
                    {
                        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
                    }
                    let mut options = tokio::fs::OpenOptions::new();
                    options.write(true).create_new(true);
                    #[cfg(unix)]
                    options.mode(0o600);
                    let mut file = options
                        .open(&temp_path)
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    let mut field = field;
                    while let Some(chunk) =
                        field.chunk().await.map_err(|_| StatusCode::BAD_REQUEST)?
                    {
                        total_bytes = total_bytes
                            .checked_add(chunk.len() as u64)
                            .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
                        if total_bytes > MAX_MODEL_UPLOAD_BYTES as u64 {
                            return Err(StatusCode::PAYLOAD_TOO_LARGE);
                        }
                        file.write_all(&chunk)
                            .await
                            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    }
                    file.sync_all()
                        .await
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    output = Some(file);
                    uploaded_name = Some(file_name);
                }
                _ => return Err(StatusCode::BAD_REQUEST),
            }
        }
        let file = output.ok_or(StatusCode::BAD_REQUEST)?;
        drop(file);
        let file_name = uploaded_name.ok_or(StatusCode::BAD_REQUEST)?;
        let name = display_name
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::path::Path::new(&file_name)
                    .file_stem()
                    .and_then(|v| v.to_str())
                    .map(str::to_owned)
            })
            .ok_or(StatusCode::BAD_REQUEST)?;
        let import_path = temp_path.clone();
        let imported = tokio::task::spawn_blocking(move || {
            model_manager.import_staged_gguf(&import_path, &name, license.as_deref())
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::BAD_REQUEST)?;
        Ok((StatusCode::CREATED, Json(imported)))
    }
    .await;
    let _ = tokio::fs::remove_file(&temp_path).await;
    result
}

async fn read_bounded_multipart_text(
    mut field: axum::extract::multipart::Field<'_>,
    max_bytes: usize,
) -> Result<String, StatusCode> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|_| StatusCode::BAD_REQUEST)? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| StatusCode::BAD_REQUEST)
}

async fn model_container(
    State(state): State<ApiState>,
    Path(model_id): Path<String>,
) -> Result<Json<Option<String>>, StatusCode> {
    let controller = state.controller.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    controller
        .inference_container_for_model(&model_id)
        .map(Json)
        .map_err(|error| controller_status(&error))
}

async fn list_models(State(state): State<ApiState>) -> Result<Json<Vec<ModelRecord>>, StatusCode> {
    let storage = state.storage.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let models = tokio::task::spawn_blocking(move || storage.list_models())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(models))
}

async fn host_resources(
    State(state): State<ApiState>,
) -> Result<Json<HostResourceSnapshot>, StatusCode> {
    if let Some(snapshot) = state.host_resource_cache.read().await.clone() {
        return Ok(Json(snapshot));
    }

    // Router construction may happen outside a Tokio runtime in embedded
    // callers and tests. Provide a one-off bounded fallback until monitoring
    // has populated the cache.
    let provider = Arc::clone(&state.host_resources);
    tokio::task::spawn_blocking(move || Json(provider.snapshot()))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn runtime_status(State(state): State<ApiState>) -> Json<Vec<RuntimeInfo>> {
    Json(state.runtimes().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_monitor::{DiskResourceSnapshot, GpuResourceSnapshot};

    struct MockHostResourceProvider;

    impl HostResourceProvider for MockHostResourceProvider {
        fn snapshot(&self) -> HostResourceSnapshot {
            HostResourceSnapshot {
                cpu_logical_threads: 8,
                cpu_physical_cores: Some(4),
                memory_total_bytes: 16_000,
                memory_used_bytes: 6_000,
                memory_available_bytes: 10_000,
                disks: vec![DiskResourceSnapshot {
                    name: "test-disk".into(),
                    mount_point: "/".into(),
                    filesystem: "test-fs".into(),
                    total_bytes: 100,
                    available_bytes: 40,
                    used_bytes: 60,
                }],
                gpu: GpuResourceSnapshot {
                    detected: None,
                    devices: Vec::new(),
                    telemetry_available: false,
                    note: "GPU telemetry unavailable in test provider.",
                },
            }
        }
    }

    #[test]
    fn runtime_config_inference_image_is_preserved_by_api_state_constructors() {
        let image = format!("ghcr.io/vzsca/qwark/inference@sha256:{}", "a".repeat(64));
        let config = RuntimeConfig {
            inference_image: Some(image.clone()),
            ..RuntimeConfig::default()
        };
        let state = ApiState::with_runtime_config(Registry::default(), config);
        assert_eq!(state.inference_image.as_deref(), Some(image.as_str()));

        let config = RuntimeConfig {
            inference_image: Some(image.clone()),
            ..RuntimeConfig::default()
        };
        let state = ApiState::with_runtime_config_and_component_root(
            Registry::default(),
            config,
            PathBuf::from("components"),
        );
        assert_eq!(state.inference_image.as_deref(), Some(image.as_str()));
    }

    #[test]
    fn every_file_under_ui_is_embedded_as_an_asset() {
        fn collect(dir: &std::path::Path, root: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, root, found);
                } else {
                    let relative = path.strip_prefix(root).unwrap();
                    found.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
        let mut files = Vec::new();
        collect(&root, &root, &mut files);
        for file in files
            .into_iter()
            .filter(|file| file != "index.html" && file != "README.md")
        {
            assert!(
                UI_ASSETS.iter().any(|(name, _, _)| *name == file),
                "ui/{file} is not listed in UI_ASSETS"
            );
        }
    }

    #[tokio::test]
    async fn workspace_shell_and_assets_are_served_without_an_operator_session() {
        use tower::ServiceExt;

        let app = router(Registry::default());
        let assets = [
            ("/", "text/html", "data-page=\"chat\""),
            (
                "/chat/0b6f0c1e-1d9a-4e0a-9c3e-2f1c5b7a8d90",
                "text/html",
                "data-page=\"chat\"",
            ),
            ("/models", "text/html", "data-page=\"models\""),
            ("/status", "text/html", "data-page=\"status\""),
            ("/assets/css/base.css", "text/css", ":root"),
            ("/assets/css/chat.css", "text/css", ".composer"),
            ("/assets/js/main.js", "text/javascript", "initAuth"),
            ("/assets/js/pages/chat.js", "text/javascript", "mount"),
            ("/assets/js/pages/models.js", "text/javascript", "mount"),
            ("/assets/js/pages/status.js", "text/javascript", "mount"),
            (
                "/assets/js/pages/skills-tools.js",
                "text/javascript",
                "mount",
            ),
            ("/assets/pages/chat.html", "text/html", "composer"),
            (
                "/assets/pages/models.html",
                "text/html",
                "model-import-form",
            ),
            ("/assets/pages/status.html", "text/html", "health-grid"),
            ("/assets/pages/skills-tools.html", "text/html", "tools-list"),
        ];

        let legacy = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/skills-tools")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legacy.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(legacy.headers().get(header::LOCATION).unwrap(), "/skills");

        for (path, expected_content_type, expected_marker) in assets {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::HOST, "127.0.0.1:4317")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with(expected_content_type))
            );
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&body).contains(expected_marker),
                "asset {path} did not contain its expected marker"
            );
        }
    }

    #[test]
    fn core_inference_profile_uses_the_configured_immutable_image() {
        let image = format!(
            "ghcr.io/vzsca/qwark/qwark-llama-cpp-cpu@sha256:{}",
            "a".repeat(64)
        );
        let profile = core_inference_profile(&image, InferenceResourcePreset::Balanced);

        assert_eq!(profile.kind, crate::workload::WorkloadKind::Inference);
        assert_eq!(profile.image, image);
        assert_eq!(profile.mounts.len(), 1);
        assert_eq!(profile.mounts[0].container_target, "/model.gguf");
        assert_eq!(
            profile.mounts[0].access,
            crate::workload::MountAccess::ReadOnly
        );
        assert!(profile.read_only_rootfs);
        assert!(profile.no_new_privileges);
        assert!(!profile.privileged);
        assert!(profile.published_ports.is_empty());
        assert!(!profile.host_network);
        profile.validate().unwrap();
    }

    #[test]
    fn core_inference_resource_presets_keep_their_limits() {
        let image = format!("ghcr.io/vzsca/qwark/inference@sha256:{}", "b".repeat(64));
        let compact = core_inference_profile(&image, InferenceResourcePreset::Compact);
        let balanced = core_inference_profile(&image, InferenceResourcePreset::Balanced);
        let performance = core_inference_profile(&image, InferenceResourcePreset::Performance);

        assert_eq!(
            (compact.cpu_millis, compact.memory_bytes, compact.pids_limit),
            (1_000, 2 * 1024 * 1024 * 1024, 96)
        );
        assert_eq!(
            (
                balanced.cpu_millis,
                balanced.memory_bytes,
                balanced.pids_limit
            ),
            (2_000, 4 * 1024 * 1024 * 1024, 128)
        );
        assert_eq!(
            (
                performance.cpu_millis,
                performance.memory_bytes,
                performance.pids_limit
            ),
            (4_000, 8 * 1024 * 1024 * 1024, 256)
        );
    }

    #[test]
    fn reserved_inference_component_identity_cannot_be_shadowed() {
        let expected = crate::manifest::inference_component_manifest();
        let mut registry = Registry::default();
        ensure_reserved_inference_component(&mut registry).unwrap();
        assert_eq!(registry.get(INFERENCE_COMPONENT_ID), Some(&expected));

        let mut conflicting_registry = Registry::default();
        let mut conflicting_manifest = expected;
        conflicting_manifest.name = "Untrusted replacement".into();
        conflicting_registry.register(conflicting_manifest).unwrap();
        assert!(ensure_reserved_inference_component(&mut conflicting_registry).is_err());
    }

    #[test]
    fn router_construction_is_safe_without_a_tokio_runtime() {
        let _router = router(Registry::default());
    }

    #[tokio::test]
    async fn local_auth_routes_bootstrap_cookie_sessions_and_enforce_csrf() {
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!(
            "qwark-auth-api-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("auth.sqlite3");
        let auth = Arc::new(LocalAuth::open(&database).unwrap());
        let app =
            router_with_state(ApiState::new(Registry::default()).with_local_auth(auth.clone()));

        let status = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/auth/status")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
        let status_body = axum::body::to_bytes(status.into_body(), 4096)
            .await
            .unwrap();
        let status_json: serde_json::Value = serde_json::from_slice(&status_body).unwrap();
        assert!(status_json["setup_required"].as_bool().unwrap());

        let bootstrap_token = auth.bootstrap_token_for_terminal().unwrap().unwrap();
        let missing_token = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/register")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "username": "test-owner",
                            "display_name": "Test Owner",
                            "password": "correct-horse-battery-staple"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_token.status(), StatusCode::UNAUTHORIZED);

        let registration = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/register")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "username": "test-owner",
                            "display_name": "Test Owner",
                            "password": "correct-horse-battery-staple",
                            "bootstrap_token": bootstrap_token
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(registration.status(), StatusCode::CREATED);
        let cookie = registration
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let registration_body = axum::body::to_bytes(registration.into_body(), 4096)
            .await
            .unwrap();
        let registration_json: serde_json::Value =
            serde_json::from_slice(&registration_body).unwrap();
        let initial_csrf = registration_json["csrf_token"].as_str().unwrap().to_owned();

        let me = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/auth/me")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me.status(), StatusCode::OK);
        let me_body = axum::body::to_bytes(me.into_body(), 4096).await.unwrap();
        let me_json: serde_json::Value = serde_json::from_slice(&me_body).unwrap();
        assert_eq!(me_json["username"], "test-owner");
        let refreshed_csrf = me_json["csrf_token"].as_str().unwrap();
        assert_eq!(initial_csrf, refreshed_csrf);

        let logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/logout")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .header("x-qwark-csrf", &initial_csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);

        let revoked_session = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/logout")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .header("x-qwark-csrf", refreshed_csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked_session.status(), StatusCode::UNAUTHORIZED);
        drop(app);
        drop(auth);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn router_enforces_local_account_cookie_auth_and_csrf_for_chat_routes() {
        use std::fs;
        use tower::ServiceExt;

        struct TestBackend;

        #[async_trait::async_trait]
        impl crate::chat::InferenceBackend for TestBackend {
            async fn generate(
                &self,
                _model: &ModelRecord,
                _context: &[crate::storage::Message],
                events: Option<tokio::sync::mpsc::Sender<ChatStreamEvent>>,
            ) -> Result<String, String> {
                if let Some(events) = events {
                    events
                        .send(ChatStreamEvent::Token {
                            content: "test ".into(),
                        })
                        .await
                        .map_err(|_| "test stream disconnected".to_owned())?;
                    events
                        .send(ChatStreamEvent::Token {
                            content: "response".into(),
                        })
                        .await
                        .map_err(|_| "test stream disconnected".to_owned())?;
                }
                Ok("test response".into())
            }
        }

        let root = std::env::temp_dir().join(format!(
            "qwark-api-session-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_model(&ModelRecord {
                id: "api-test-model".into(),
                name: "API test model".into(),
                format: "gguf".into(),
                relative_path: "api-test-model.gguf".into(),
                size_bytes: 32,
                sha256: Some("b".repeat(64)),
                license: None,
                created_at: String::new(),
            })
            .unwrap();
        let conversation = storage.create_conversation("API streaming").unwrap();
        let conversation_id = conversation.id.clone();
        let chat = Arc::new(ChatService::new(storage.clone(), Arc::new(TestBackend)));
        let local_auth = Arc::new(LocalAuth::open(&paths.database).unwrap());
        let credentials = local_auth
            .register("test-owner", "Test Owner", "correct-horse-battery-staple")
            .unwrap();
        let cookie = format!("qwark_session={}", credentials.token);
        let csrf_token = credentials.csrf_token;
        let mut state = ApiState::new(Registry::default())
            .with_storage(storage)
            .with_local_auth(local_auth);
        state.chat = Some(chat);
        let generation_slots = Arc::clone(&state.chat_generation_slots);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        state
            .active_chat_requests
            .lock()
            .unwrap()
            .insert("request-test".into(), cancel_tx);
        let app = router_with_state(state);

        let unauthenticated = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/conversations")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let authenticated = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/conversations")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authenticated.status(), StatusCode::OK);

        let occupied_slots = generation_slots
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_CHAT_GENERATIONS as u32)
            .await
            .unwrap();
        let overloaded = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/conversations/{conversation_id}/messages"))
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .header("x-qwark-csrf", &csrf_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "model_id": "api-test-model",
                            "content": "queued request"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(overloaded.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(occupied_slots);

        let streamed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/conversations/{conversation_id}/messages"))
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .header("x-qwark-csrf", &csrf_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "model_id": "api-test-model",
                            "content": "hello"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        assert!(streamed.headers().contains_key("x-qwark-request-id"));
        let stream_body = axum::body::to_bytes(streamed.into_body(), 16 * 1024)
            .await
            .unwrap();
        let stream_text = String::from_utf8(stream_body.to_vec()).unwrap();
        assert!(stream_text.contains(r#""type":"token""#));
        assert!(stream_text.contains(r#""type":"done""#));
        assert!(stream_text.contains("test response"));

        let missing_csrf = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/chat/requests/request-test")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_csrf.status(), StatusCode::UNAUTHORIZED);
        assert!(!*cancel_rx.borrow());

        let cancelled = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/chat/requests/request-test")
                    .header(header::HOST, "127.0.0.1:4317")
                    .header(header::COOKIE, &cookie)
                    .header("x-qwark-csrf", &csrf_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::ACCEPTED);
        assert!(*cancel_rx.borrow());

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn ui_pages_and_page_assets_are_served() {
        use tower::ServiceExt;

        let app = ui_pages::router().with_state(ApiState::new(Registry::default()));
        for (path, page_name) in [
            ("/dashboard", "dashboard"),
            ("/settings", "settings"),
            ("/library", "library"),
            ("/skills", "skills"),
            ("/tools", "tools"),
            ("/health", "status"),
            ("/signin", "signin"),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(response.into_body(), 128 * 1024)
                .await
                .unwrap();
            let html = String::from_utf8_lossy(&body);
            if path != "/signin" {
                assert!(
                    html.contains(&format!("data-page=\"{page_name}\"")),
                    "{path} did not render the expected page marker"
                );
            }
        }

        for path in [
            "/pages-assets/js/pages/dashboard.js",
            "/pages-assets/js/pages/settings.js",
            "/pages-assets/js/pages/library.js",
            "/pages-assets/js/pages/skills.js",
            "/pages-assets/js/pages/tools.js",
            "/pages-assets/js/signin.js",
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(
                response.headers().get(header::CONTENT_TYPE).is_some(),
                "{path} has no content type"
            );
        }
    }

    #[tokio::test]
    async fn health_routes_are_available_without_an_operator_session() {
        use tower::ServiceExt;

        let app = router(Registry::default());
        let health_api = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_api.status(), StatusCode::OK);
        let health_body = axum::body::to_bytes(health_api.into_body(), 4096)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&health_body).contains("\"status\":\"ok\""));

        let health_page = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(header::HOST, "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_page.status(), StatusCode::OK);
        let page_body = axum::body::to_bytes(health_page.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&page_body).contains("Qwark Health"));
    }

    #[tokio::test]
    async fn health_endpoint_returns_service_status() {
        let response = health().await.0;
        assert_eq!(response["status"], "ok");
        assert_eq!(response["api_version"], "v1");
    }

    #[tokio::test]
    async fn component_state_returns_an_empty_list_by_default() {
        let state = ApiState::new(Registry::default());
        assert!(state.components().await.is_empty());
    }

    #[tokio::test]
    async fn registry_monitor_refreshes_components_after_installation() {
        use crate::manifest::{ComponentKind, MANIFEST_API_VERSION, Permission};
        use crate::runtime::RuntimeKind;
        use std::{fs, time::Duration};

        let root = std::env::temp_dir().join(format!(
            "qwark-api-registry-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let components_root = root.join("components");
        let state_root = root.join("state");
        let package = components_root.join("sample-skill");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        let manifest = ComponentManifest {
            api_version: MANIFEST_API_VERSION.into(),
            id: "sample-skill".into(),
            name: "Sample skill".into(),
            version: "0.1.0".into(),
            description: String::new(),
            kind: ComponentKind::Skill,
            runtime: RuntimeKind::Remote,
            permissions: vec![Permission::Network],
            dependencies: Vec::new(),
        };
        fs::write(
            package.join("component.yaml"),
            serde_yaml::to_string(&manifest).unwrap(),
        )
        .unwrap();

        let permissions =
            Arc::new(PermissionStore::open(state_root.join("permissions.json")).unwrap());
        let state = ApiState::with_runtime_config_and_component_root_and_permissions(
            Registry::default(),
            RuntimeConfig::default(),
            components_root,
            Arc::clone(&permissions),
        );
        state.start_registry_monitor();
        for _ in 0..50 {
            let component_loaded = state
                .components()
                .await
                .iter()
                .any(|component| component.id == "sample-skill");
            let permission_request_recorded = permissions
                .pending_requests()
                .unwrap()
                .contains_key("sample-skill");
            if component_loaded && permission_request_recorded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let components = state.components().await;
        assert_eq!(components.len(), 2);
        assert!(
            components
                .iter()
                .any(|component| component.id == "sample-skill")
        );
        assert!(
            components
                .iter()
                .any(|component| component.id == INFERENCE_COMPONENT_ID)
        );
        permissions
            .approve("sample-skill", Permission::Network)
            .unwrap();
        assert!(
            permissions
                .permission_set_for("sample-skill")
                .unwrap()
                .allows(&Permission::Network)
        );

        fs::remove_dir_all(package).unwrap();
        for _ in 0..30 {
            let component_removed = !state
                .components()
                .await
                .iter()
                .any(|component| component.id == "sample-skill");
            let permission_request_removed = !permissions
                .pending_requests()
                .unwrap()
                .contains_key("sample-skill");
            if component_removed && permission_request_removed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let components = state.components().await;
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].id, INFERENCE_COMPONENT_ID);
        assert!(
            !permissions
                .permission_set_for("sample-skill")
                .unwrap()
                .allows(&Permission::Network)
        );
        assert!(
            !permissions
                .pending_requests()
                .unwrap()
                .contains_key("sample-skill")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn runtime_status_reports_the_configured_docker_adapter() {
        let state = ApiState::new(Registry::default());
        state.runtime.refresh().await;
        let runtimes = state.runtimes().await;
        assert_eq!(runtimes.len(), 2);
        assert_eq!(runtimes[0].kind, crate::runtime::RuntimeKind::Docker);
        assert_eq!(runtimes[1].kind, crate::runtime::RuntimeKind::Podman);
        assert!(runtimes[0].capabilities.container_lifecycle);
        assert!(runtimes[0].capabilities.resource_limits);
        assert!(runtimes[0].capabilities.isolated_network);
        assert!(runtimes[0].capabilities.read_only_rootfs);
        assert_eq!(
            runtimes[1].capabilities,
            crate::runtime::RuntimeCapabilities::default()
        );
        assert!(runtimes.iter().all(|runtime| {
            matches!(
                runtime.health,
                crate::runtime::RuntimeHealth::Available
                    | crate::runtime::RuntimeHealth::Unavailable
                    | crate::runtime::RuntimeHealth::Degraded
            )
        }));
    }

    #[test]
    fn model_import_uses_the_long_upload_timeout() {
        assert_eq!(
            request_timeout_for_path("/v1/models/import"),
            Duration::from_secs(30 * 60)
        );
        assert_eq!(
            request_timeout_for_path("/v1/models"),
            Duration::from_secs(10)
        );
    }

    #[tokio::test]
    async fn host_resource_state_uses_the_injected_provider() {
        let state = ApiState::with_host_resources(Registry::default(), MockHostResourceProvider);
        let snapshot = state.host_resources.snapshot();
        assert_eq!(snapshot.cpu_logical_threads, 8);
        assert_eq!(snapshot.memory_available_bytes, 10_000);
        assert_eq!(snapshot.disks[0].used_bytes, 60);
        assert!(!snapshot.gpu.telemetry_available);
    }
}
