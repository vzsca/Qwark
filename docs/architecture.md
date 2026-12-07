# Core architecture (initial contract)

This document records the current implementation boundary. The core discovers and validates component manifests and exposes a loopback-only read API. A runtime manager with read-only Docker and Podman health probes, a Docker container adapter, an explicit permission-grant model and a local component package manager are present. No component code is executed by the installer.

## Local application state

The Core resolves a stable per-user data directory independently of the current working directory. It creates separate `models`, `logs` and `cache` directories and opens `state.sqlite3`. On Unix, the application directories are restricted to owner-only permissions. Windows uses the current user's local application-data directory.

The SQLite database uses explicit schema migrations tracked through `PRAGMA user_version`. Migration v1 creates:

- `models`: model metadata and a relative path under the managed models directory; model binaries are never stored in SQLite;
- `conversations`: persistent conversation identity, title and timestamps;
- `messages`: ordered system/user/assistant messages with a foreign key and cascade deletion;
- `settings`: JSON-encoded application settings with bounded values.

Conversation creation, rename, listing and deletion are available through the storage module. Message insertion updates the conversation timestamp and allocates its sequence number in a transaction. Model metadata and JSON settings have persistence APIs. The Core initializes this storage at startup.

The model manager can import local GGUF files into the managed model directory, calculate SHA-256 while copying, reject symlink sources, and remove catalogue-managed files. The CLI exposes `models list`, `models import` and `models remove`; `GET /v1/models` exposes catalogue metadata. Imports are local-file copies only: there is no remote model downloader, GGUF parser/metadata extraction, inference engine, chat HTTP route or UI. Database access is currently synchronous behind a process-local mutex; API integration must move blocking database work off Tokio request workers and apply bounded concurrency. Database symlink checks are a defensive preflight, not a race-free filesystem sandbox; the data directory must remain user-controlled and private.


## Component model

A component manifest identifies a component independently from its implementation. The initial schema is `qwark/v1` and is represented by `ComponentManifest` in `crates/qwark-core/src/manifest.rs`.

- `model`: an inference model or model-serving endpoint.
- `tool`: an executable capability.
- `skill`: instructions/workflow metadata; it need not execute code.
- `plugin`: a package grouping one or more capabilities.

The manifest declares a runtime, requested permissions and optional component dependencies. A declaration is not a grant: permissions must be explicitly granted by the operator.

## Component package manager

`ComponentManager` installs a local package directory containing `component.yaml` into the configured component root. Installation validates the manifest, verifies that declared dependencies are already installed, copies files to a staging directory and renames the staging directory into place. Install and uninstall operations are serialized across Qwark processes with an owner-only lock file inside the canonical component root. The staged manifest is parsed again and must exactly match the manifest validated before copying.

The initial installer rejects symbolic links and unsupported filesystem entries. It enforces limits of 2,048 files, 8,192 filesystem entries, 256 MiB total package size, a 1 MiB manifest and 32 directory levels. Unknown manifest fields are rejected, and the manifest ID must match its containing component directory. It does not download packages, execute install hooks, pull images or grant permissions. The CLI exposes `components list`, `components install`, `components uninstall` and `components order`. Uninstallation is refused while another installed component depends on the target.

`installation_order()` resolves the installed dependency graph and returns dependencies before dependents. Missing dependencies and cycles are errors.

## Discovery

At startup, the core scans immediate subdirectories of `./components` for `component.yaml` or `component.yml`. Invalid entries are reported and skipped. Component IDs must be unique. When the API is running, a background task rebuilds the catalogue from the configured root every 2 seconds and atomically publishes a new snapshot. A failed directory scan retains the last known-good registry; individual invalid manifests are logged and skipped. The same refresh reconciles the persistent permission store: requests mirror the installed manifests, removed components lose all stored grants, and grants for permissions no longer declared are revoked. This makes CLI package installation and removal visible without restarting the Core and also cleans up permissions after direct filesystem deletion.

## Permissions

`PermissionSet` represents the grants supplied to a protected operation and starts empty. A component manifest only declares requested permissions; loading or installing it does not change this set.

`PermissionStore` stores requested permissions separately from grants, only permits grants for declared permissions, validates persisted IDs and ensures every stored grant remains a subset of the component's requested permissions, and supports revocation and component cleanup. Mutations build a candidate state, write it atomically, then update memory. A separate owner-only lock file serializes access across processes; each read or mutation reloads the latest persisted state while holding that lock, preventing a long-running process from overwriting a newer CLI revocation. Permission request, grant, revocation and uninstall-cleanup attempts are written to the audit log. Store and lock files are opened without following symlinks on Unix or Windows reparse points, and broad permissions are rejected on Unix. The Core opens this store at startup and reconciles it with the installed catalogue at startup and on each live registry refresh. Direct package deletion and invalid or removed manifests therefore cannot leave grants attached to absent components. The store is still not a user-facing approval interface: there is no UI or API route for granting permissions.

## Audit log and action approvals

`AuditLog` writes structured JSON Lines records with a monotonic sequence number, previous-record hash and SHA-256 digest. Appends use an owner-only cross-process lock, no-follow file opens, bounded record sizes, rollback on a partial write failure and `sync_data`. `verify_chain()` detects altered records and broken sequence/hash links. Legacy records without chain metadata are accepted only as an unverified prefix. The log still refuses to exceed 64 MiB and has no automatic rotation or external trust anchor; operators must archive it explicitly. Its coordination lock is also required to be a regular owner-only file on Unix. Audit summaries must remain short and non-sensitive: secrets, credentials and raw tool arguments must never be written to the log.

`ApprovalQueue` captures a component ID, required permission, human-readable summary and exact JSON payload. Tickets use 128-bit random UUIDs and a monotonic `Instant` expiry while exposing wall-clock timestamps for display. Requests expire after at most 15 minutes, are never automatically approved, and cannot be consumed until explicitly approved. The queue purges expired records when accessed and is capped at 32 pending records per component and 1,024 globally. Approval summaries are generated from validated request fields rather than caller-supplied prose.

The approval queue is currently in-memory: pending requests are discarded when the core process exits. The `RuntimeController` now connects the persistent permission store, approval queue, audit log and container runtime adapter at the library boundary. It refuses to create approval requests without an existing `container_management` grant, requires a separate explicit one-time approval for every create/start/stop/remove operation, binds the ticket to the exact operation payload, and reloads the grant immediately before dispatch so revocation after approval blocks execution. It also records dispatch start and completion outcomes.

The controller, approval queue and raw runtime lifecycle APIs are crate-private, and `PermissionSet` cannot be granted or revoked by external callers. The controller is not wired to startup, CLI, HTTP API or an AI/tool dispatcher. Actor identities are caller-supplied inside the trusted in-process boundary and are not an authentication mechanism. The API rejects non-local Host/Origin headers, caps request bodies, limits concurrency and applies a handler timeout. The API remains read-only; any future mutation route requires authenticated operator handles and CSRF/request-origin controls. An audit write failure after a runtime operation may leave the caller uncertain whether the operation completed; callers should inspect runtime state before retrying. These primitives are a stronger internal authorization boundary, not a complete application security boundary.

## Resource accounting

`ResourceManager` provides thread-safe, in-memory reservations against a capacity explicitly supplied by the caller. Its resource vector tracks CPU in millicores, memory bytes, storage bytes, process IDs and optional GPU-memory bytes. Reservations are atomic under a mutex, reject overcommit and can be released individually or by component. Snapshots expose configured capacity, reserved amounts, remaining amounts and active lease count.

The `RuntimeController` now reserves the resource vector attached to a container creation request before dispatching creation. If the runtime rejects creation, the reservation is released. Successful creation keeps a lease associated with the returned container ID; successful removal releases it. Reservations are intentionally conservative and remain held while a container is stopped, until it is removed. The Docker adapter applies the requested CPU, memory and PID limits to the container at creation time.

This is still not host telemetry. Capacity is supplied by the caller; the module does not detect physical RAM, CPU topology, free disk space, GPU devices or VRAM, inspect live workload usage, persist leases, or schedule priorities. Storage reservations are accounting-only because this adapter does not configure a Docker storage quota. The current Docker adapter rejects non-zero GPU-memory limits because it cannot enforce them. Leases and container-to-lease tracking are in memory and are lost on process restart; existing containers are not automatically reconciled. The same resource integration is not yet available for inference engines, VMs, Podman or native processes.


## Runtime discovery

`RuntimeManager` owns the configured runtime adapters and probes each one with a three-second per-runtime deadline. The initial manager registers Docker and Podman and reports each result independently through `GET /v1/runtimes`; an unavailable or slow runtime does not prevent the other runtime from being reported. Probe failures are represented as runtime health states rather than failing the whole endpoint.

The Docker adapter reports Docker Engine availability and server version. The Podman adapter performs a read-only `podman info --format json` probe and reports the detected version. Both probes require an absolute executable path, use a minimal environment allowlist (preserving only required user configuration and platform paths while excluding runtime override variables), use null stdin, bound output and kill the child process if the probe is cancelled or times out. Docker inspects the explicitly named `default` context and rejects SSH, non-loopback TCP and unknown endpoint schemes; each Docker operation is pinned to the inspected local Unix socket, Windows named pipe or loopback TCP endpoint instead of trusting ambient context overrides.

Podman support is deliberately limited to discovery. It does not create, start, stop, list or remove containers and advertises no workload capabilities. Each adapter declares the controls it currently enforces: container lifecycle, resource limits, isolated networking and a read-only root filesystem. Docker advertises the controls enforced by its current container profile. A workload can express minimum RuntimeRequirements; the manager selects the first registered adapter that is healthy and satisfies every requirement. Registration order is the deterministic tie-breaker (Docker before Podman by default). If no adapter qualifies, selection returns no runtime and never silently weakens requirements. Selection is a compatibility decision only: runtime health and capabilities do not grant permissions or bypass approvals.


## Runtime monitoring

The API router starts a single background monitor per `RuntimeManager` when a Tokio runtime is available; the first runtime-status request retries startup if the router was constructed outside a runtime. The task holds only a weak manager reference and exits after the API state is dropped. The monitor performs an initial probe, then refreshes its cached status every 15 seconds. Each adapter is probed sequentially with a three-second deadline; an individual timeout or failure is represented in that adapter's status and does not stop the monitor. `GET /v1/runtimes` reads the last completed snapshot and does not spawn a process or perform a fresh probe. The initial snapshot can be empty until the first probe completes.

When a runtime changes between available, unavailable or degraded states, the monitor emits a structured tracing event. Changes to the human-readable detail are also logged, allowing detected version changes to be observed without parsing logs as an API. Monitoring is read-only: it does not start, stop, restart or repair Docker or Podman. The monitor exits after the owning API state is dropped; it does not keep the manager alive.

## Runtime configuration

Runtime health reports include stable machine-readable diagnostic codes alongside human-readable details. Codes distinguish missing executables, executable permission failures, daemon connectivity failures, probe timeouts and malformed responses. They are diagnostic hints only and never grant runtime permissions.

At startup, the CLI loads `./qwark-runtime.json`, or the absolute path specified by `QWARK_RUNTIME_CONFIG`. A missing file selects the built-in platform-specific executable candidates. The strict JSON schema accepts only optional `docker_executable` and `podman_executable` absolute paths. Unknown fields, symlinks, non-regular files and files larger than 16 KiB are rejected. The file is opened without following symlinks or Windows reparse points, and the opened handle is validated before its contents are read. The file is read once at startup; changes require a core restart.

Explicit paths are operator configuration, not runtime auto-discovery. Qwark does not consult the inherited `PATH`, and the configuration does not enable any new runtime capabilities. An executable override that cannot be launched is reported as an unavailable runtime by `GET /v1/runtimes`.

## Initial Docker adapter

The adapter uses the Docker CLI without invoking a shell. A runtime-neutral `ContainerRuntimeAdapter` contract defines listing, creation, start, stop and removal operations; Docker is the first implementation. It supports Docker Engine health detection, listing containers, creating containers with a fixed restrictive profile, and starting, stopping or removing containers by validated hexadecimal ID. Container creation and lifecycle operations require an explicit `container_management` grant. Removal is non-forced and does not request volume deletion.

Container creation currently requires an image already present locally and pinned by SHA-256 digest. It uses `--pull=never`, places an explicit `--` before the image argument, disables networking, makes the root filesystem read-only, drops all Linux capabilities, enables `no-new-privileges`, runs as UID/GID 65532, and applies CPU, memory and PID limits. Containers receive managed/component/approval labels; list and lifecycle operations are component-scoped and lifecycle operations verify ownership with Docker inspect. A timeout recovery path searches by unique approval label. The Docker executable must be an absolute path. The CLI receives a minimal environment allowlist and null stdin; `DOCKER_HOST` and `DOCKER_CONTEXT` are not inherited. Before each operation, Qwark inspects the explicitly named `default` context, rejects remote or unknown endpoint schemes, and passes the validated local endpoint explicitly with `--host`. This prevents a context configured for an SSH host or a non-loopback TCP daemon from silently redirecting Qwark operations. A restricted 64 MiB `/tmp` tmpfs is the only writable filesystem location. Container JSON logs are rotated at 10 MiB per file with at most three files. Host mounts, published ports, privileged mode and caller-selected network settings are not configurable.

Docker CLI calls have a 30-second timeout and stdout/stderr are read with a 64 KiB per-stream limit. The adapter exposes lifecycle operations through a runtime-neutral trait, but no HTTP endpoint or CLI command invokes them yet. The adapter does not yet provide a complete sandbox or a defense against a compromised Docker daemon or host kernel. Runtime operations are not exposed through HTTP, and the persistent permission store exists as a library module, but there is no user-facing approval workflow or protected API integration yet.

## Local API

The server binds to `127.0.0.1:4317` only. Component data is resolved relative to the current working directory (`./components`), or from an absolute `QWARK_COMPONENTS_DIR` override. The API catalogue is refreshed every 2 seconds while the Core is running.

- `GET /health`: service health.
- `GET /v1/components`: discovered and validated component manifests.
- `GET /v1/host/resources`: current host CPU topology, memory and mounted-disk snapshot.
- `GET /v1/runtimes`: independent read-only Docker and Podman health status. Unavailable runtimes are reported in the response; the endpoint does not start or mutate containers.

The router rejects non-loopback Host and Origin headers, limits request bodies to 16 KiB, caps concurrent requests at 32 and applies a 10-second handler timeout. The API remains read-only and unauthenticated; do not add mutation endpoints before implementing authenticated operator capabilities and CSRF/request-origin controls.
