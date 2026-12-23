# Qwark

> A local-first, modular platform for orchestrating AI models, tools, skills and execution environments.

**Project status:** Qwark is an early Rust-core foundation, not yet a finished end-user application. The authenticated loopback API exposes conversation CRUD, token-streaming chat with explicit cancellation, and an approval-controlled Docker inference lifecycle (create, start, stop and remove). Also implemented: GGUF import, persistent storage, an owner account plus owner-managed member accounts (per-user sessions, conversations and documents), persistent revocable sessions, optional owner TOTP two-factor authentication with recovery codes, verified local backups, permission grants, audit logging, a networkless inference execution path using a Docker exec stdio tunnel, a per-user document Library with offline full-text retrieval (SQLite FTS5/BM25) that can supply chat context, and plugin management (install declarative plugins from a manifest, enable/disable, uninstall, approval-gated permission grants). A local-only Podman adapter now runs the ownership-checked container lifecycle for generic containers. The local web workspace includes first-run account creation, sign-in, chat, Library, component lists, user and plugin management in Settings, and health/model status.

Known limitations: the Library runs in-process and is not yet a separate container, and retrieval is lexical rather than embedding-based. Two-factor authentication is owner-only. Plugins installed through the API are declarative (manifest only); packages with files are installed with `qwark components install`. Podman cannot yet create inference workloads, and the Podman code is covered by tests against a fake CLI rather than a real Podman engine. A published, release-validated reference inference image and measured performance benchmarks remain outstanding. A pinned CPU llama.cpp image recipe is included and its real-GGUF Docker CI smoke test passes, but the image is not yet published or validated across supported host/runtime combinations.

## Vision

Qwark aims to provide one application and control plane where users can build their own AI environment: choose any compatible model or provider, add the tools and skills they want, and run each component in an appropriate execution environment.

Qwark must not mandate a specific AI provider, model, tool catalogue or runtime. It should work as a personal local setup and remain extensible enough for other users and community integrations.

The core and user interface should remain available while models, tools and execution environments are started only when needed. The local inference runtime and document-memory service are separate Docker workloads by default. Inference runs with Docker network mode `none`; the Core is the only control plane and uses a fixed stdio tunnel to reach the server's container-local loopback interface. Other tools and integrations may use Docker, Podman, native processes or VMs when their requirements justify it.

## Goals

- **General-purpose:** support different models, providers, tools and skills.
- **Local-first:** work locally whenever possible; remote services must be explicit integrations.
- **Modular:** add, remove or replace components without rewriting the core.
- **On demand:** start and stop components independently.
- **Secure by design:** apply least privilege, isolate workloads and require approval for sensitive operations.
- **Resource-aware:** account for RAM, VRAM, CPU, storage and available accelerators.
- **Extensible:** allow the community to build and share integrations and extensions.

## Target architecture

```text
                    Local web interface
                            |
                  Authenticated local API
                            |
                     Core / Rust
       permissions · encryption · locks · audit
             orchestration · resource control
                     /             \
                    /               \
       Core loopback proxy              Core API
              |                          |
       Docker exec stdio tunnel    (future memory adapter)
              |
       Inference container
       llama.cpp / engine
              |
       container-local loopback
              |
       read-only model mount
              |
       Managed GGUF files
```

This diagram describes logical responsibilities. It does not imply that every block must run as a separate process or container. The actual boundaries should be driven by security, reliability and execution cost.

### 1. User interface

The local web interface should provide:

- a conversation workspace and model selection;
- discovery and management of available tools and skills;
- a dashboard showing active components;
- start, stop and restart controls;
- CPU, RAM, VRAM and storage usage;
- permissions, connections and component configuration.

The interface must not depend on a model being online. It should remain usable while every model is stopped.

### 2. Core and orchestration

The core is being developed in **Rust**. It is the application's control plane and is expected to handle:

- the local API and communication with the interface;
- conversations, context and request routing;
- model, tool, skill and runtime registries;
- component lifecycle operations (installation, preparation, startup, shutdown and health);
- dependency resolution and task scheduling;
- permissions, confirmations, validation and audit logs;
- resource monitoring and error handling.

The core should remain lightweight. Heavy workloads belong in their respective services and components.

### 3. Models and inference engines

Users should be free to choose their model and inference engine, subject to hardware and software compatibility.

Examples of possible integrations, not mandatory dependencies:

- **Models:** Qwen, Llama, Mistral and other compatible model families.
- **Local inference engines:** llama.cpp, Ollama, vLLM or any server exposing a supported API.
- **Remote providers:** connectors explicitly configured by the user.

A common adapter layer should hide API differences where practical. Specific capabilities (vision, tool calling, embeddings, context size and streaming) must be declared and checked rather than assumed.

A local model is loaded by an inference engine running in its own Docker container. Model files remain in managed host storage and are mounted read-only into that container. The Core starts/stops the container, enforces resource limits and proxies all inference traffic through a loopback-only host listener and a fixed Docker exec helper. The inference container has no network interface or published ports. Imported documents, their extracted text and indexes belong to a separate memory container and isolated data store; inference containers never mount the document store. A remote model does not require a local container.

### 4. Tools, skills and plugins

Qwark distinguishes three concepts:

| Type | Responsibility |
|---|---|
| **Tool** | An executable capability that performs an action, such as calling an API, interacting with a repository or running a command in an authorized environment. |
| **Skill** | Structured instructions, capability descriptions and workflow definitions. A skill can use one or more tools. |
| **Plugin / integration** | A package that makes capabilities available to Qwark through a manifest, configuration, adapter, dependencies and potentially tools or skills. |

A skill is not necessarily a program. It can consist entirely of instructions and references to tools. Conversely, one tool can be reused by several skills.

The catalogue should be extensible and must not impose a fixed list. Potential integrations include:

- **ARTEX:** integration of a specialized tool in a dedicated environment;
- **Exegol:** a containerized cybersecurity environment;
- **GitHub:** repository browsing and authorized repository operations;
- **Terminal:** command execution in a controlled environment;
- **VMware:** virtual-machine management through a dedicated integration;
- **Visual Studio Code:** development workflow integration.

These are examples, not mandatory dependencies or currently integrated features. Tools already provided by an environment (for example, Exegol) should not be duplicated unnecessarily in other images.

### 5. Runtimes: a hybrid approach

A runtime abstraction should select an appropriate execution backend for each component.

| Runtime | Intended use |
|---|---|
| **Docker** | Preferred container runtime; an initial Rust adapter is available. |
| **Podman** | Local-only adapter with ownership-checked create, start, stop, remove and list for generic containers. Inference workloads are not supported yet. |
| **Native process** | For components that require host access or have no suitable image; subject to stricter permissions. |
| **Virtual machine** | For workloads requiring stronger system-level isolation or a different operating system. |
| **Remote service** | For APIs and models hosted outside the machine. |

The core must not depend directly on one engine. Runtime adapters should expose a common lifecycle contract while preserving the specific capabilities and limitations of each technology.

**Default policy:** use a container when appropriate; allow native processes only when necessary and explicitly authorized; use a VM when system-level isolation is justified. The selected runtime and its limitations must be visible to the user.

### 6. Component manifest

Every installable component should declare its metadata in a versioned manifest. The initial schema is YAML and uses `qwark/v1`.

The manifest can describe:

- stable identifier, name, version, description and publisher;
- component type and compatibility;
- required runtime and launch configuration;
- dependencies and resource requirements;
- exposed ports and interfaces;
- provided tools and skills;
- requested permissions and data access;
- dependencies on other components, declared by component ID;
- health checks, shutdown conditions and configurable parameters.

A manifest is a declaration, not proof of trust. The core must check requested permissions and obtain user approval where required. Third-party components must be treated as untrusted by default.

### 7. Task lifecycle

1. The user submits a request and, when needed, selects a model, tool or skill.
2. The core checks available capabilities and associated permissions.
3. It resolves dependencies and selects a compatible runtime.
4. It prepares and starts only the required components.
5. The model may request a tool call; the core validates the request before execution.
6. The result is checked and returned to the model and interface.
7. Temporary components are stopped according to their lifecycle policy.

Sensitive operations (file writes, command execution, network access, repository changes or virtual-machine operations) may require explicit confirmation. A model must never be able to grant itself additional permissions.

## Security and isolation

The planned inference and memory containers are separate trust domains. They must not communicate directly or receive unrestricted access to each other's files; the Core is the only intended broker. The implemented inference workload uses Docker network mode `none`, with no container network interface and no published ports. Core reaches the server's container-local loopback only through a random host-side listener bound to `127.0.0.1` and a fixed `docker exec` stdio helper. The future Memory service must keep its workspace data isolated and encrypted at rest with keys controlled by the Core and held through an OS-backed secret store where available. Memory decryption brokering, source validation and the encrypted workspace are architectural requirements, not implemented features yet. SQLite transactions, cross-process filesystem locks and per-resource lifecycle locks protect different consistency boundaries. Docker daemon access remains highly privileged; container isolation does not protect against host root or a compromised daemon. See [Container-first runtime architecture](docs/container-architecture.md) for the detailed security and data-flow contract.

Security must be built into the core from the beginning:

- least privilege for every component;
- no implicit unrestricted access to the host filesystem, network or user session;
- explicitly authorized volumes, directories, ports and devices;
- separated secrets, passed only to components that need them;
- local API authentication and protection against requests from unauthorized websites before exposing state-changing operations;
- validated execution parameters and resource limits;
- action logging and the ability to interrupt a task;
- versioned images and extensions, with verifiable provenance where possible.

A container improves isolation but is not, by itself, an absolute security boundary. Native processes have a broader host-access surface and should therefore be disabled by default or run only with explicit permissions and a restricted execution scope. Secrets must never be stored in plain text in manifests or logs.

Local account security includes optional TOTP two-factor authentication. Local backups cover the SQLite state, managed models and audit logs, with SHA-256 verification and a CLI restore workflow. Backups are sensitive, unencrypted directory trees; installed components, external permission files and runtime configuration are not included yet. See [Local backups and account security](docs/backups-and-security.md) for the exact scope and recovery procedure.

## Resource management

The resource manager should account for:

- available RAM and video memory;
- CPU load and thread count;
- compatible accelerators;
- disk space and model storage;
- the number and priority of active components.

Users should be able to set limits and quickly stop a model or tool. Unloading a model should release its resources to the extent supported by its inference engine.

## Project status

The repository contains an initial technical foundation. Technologies and integrations not explicitly marked as implemented are architectural plans, not available features.

| Area | Status |
|---|---|
| Vision and overall architecture | Under design |
| Rust core and local API | Loopback API; single-owner local signup/sign-in, PBKDF2-HMAC-SHA256 password hashes, 30-day SQLite-backed HttpOnly sessions and CSRF checks for non-safe methods; conversation CRUD and SSE chat; approval-controlled inference create/start/stop/remove; component catalogue, cached host telemetry and runtime status |
| Local application state | Per-user data directory, SQLite schema migration v2, GGUF model catalogue/import, persistent conversations/messages and JSON settings; authenticated conversation API and streaming chat are wired. SQLite work is offloaded from Tokio workers and history reads are bounded |
| Backups and account security | Verified manual backups of SQLite state, managed models and logs; CLI list/create/verify/restore; optional RFC 6238 TOTP with AES-GCM-encrypted seed and one-time recovery codes |
| Permission policy | Persistent grants are separate from manifest requests; the Core reconciles requests with the live catalogue and removes grants for removed or no-longer-declared permissions |
| Docker adapter | Absolute executable path, minimal environment allowlist, inspected default context, rejection of remote endpoints, explicit local endpoint pinning, restrictive creation, owner labels and ownership checks on every lifecycle mutation |
| User interface | Initial local web workspace with first-run signup/sign-in, chat, component and health views |
| Component registry and manifest | Initial `qwark/v1` schema, local discovery and declared dependencies |
| Component manager | Controlled local installation, listing, dependency ordering and protected uninstall |
| Runtime abstraction | Docker and Podman discovery, persisted executable configuration, 15-second background health monitoring, transition logs and deterministic healthy-runtime selection; Docker lifecycle only |
| Docker orchestration | Inference container create/start/stop/remove exposed through authenticated, CSRF-protected API routes; each mutation requires a one-time operator approval; generic component lifecycle remains internal |
| Podman adapter | Read-only health discovery implemented; container lifecycle and controller integration are not implemented |
| Native / VM adapters | To be evaluated and implemented incrementally |
| Model adapters | Managed GGUF catalogue and a local OpenAI-compatible streaming HTTP backend; additional engine/provider adapters remain to be designed |
| Tool and skill execution | To be specified |
| Permissions and isolation | Transactional, cross-process-locked grants; built-in Core inference component has a scoped container-management grant; every inference lifecycle mutation still requires explicit operator approval; bounded approval queue, hash-chained audit records, loopback-only sessions and CSRF enforcement |
| Resource management | Host CPU topology, memory and disk telemetry; internal controller reserves resources around Docker create/remove; Docker applies CPU, RAM and PID limits; no GPU telemetry, persistent leases, startup reconciliation or storage quota |
| Inference performance | OpenAI-compatible SSE token streaming, request cancellation on client disconnect or explicit API request, reusable HTTP connection pools, bounded response size and request timeouts. No TTFT/tokens-per-second benchmarks, GPU telemetry, VRAM-aware scheduler or dynamic batching yet |
| Tests, documentation and examples | Initial unit tests, CI, architecture documentation and a skill example |

## Building and running

Install Rust 1.89 or newer, then run these commands from the repository root. Regenerate and commit `Cargo.lock` whenever workspace dependencies change:

```bash
cargo generate-lockfile
cargo fmt --all -- --check
cargo check --locked --workspace
cargo test --locked --workspace
```

Start Qwark Core and its bundled local web interface:

```bash
cargo run --locked -p qwark-core
```

Open `http://127.0.0.1:4317` in your browser. The interface is served directly by Qwark Core; pair it with the one-time code printed in the terminal. The Models workspace supports GGUF upload, catalogue display, model selection, and approval-gated inference container creation/start/stop. The one-time approval challenge remains displayed in the Core terminal and must be entered in the browser dialog. The API and UI bind to loopback only. The API binds to `http://127.0.0.1:4317` by default; set `QWARK_API_PORT` to choose another local port. Sensitive approval challenges are printed to the Core terminal and must be entered separately by the operator; they are not returned by the approval API. Components are discovered from immediate subdirectories of `./components` relative to the current working directory, or from the absolute path configured by `QWARK_COMPONENTS_DIR`; each contains `component.yaml` or `component.yml`. The catalogue is refreshed in the background every 2 seconds, so successful CLI installs and removals become visible without restarting the Core.

The `examples/hello-skill` directory demonstrates the manifest format but is not installed or loaded automatically.

### Component CLI

The component manager installs a local package directory containing `component.yaml` or `component.yml`. It validates the manifest and declared dependencies, rejects YAML anchors and aliases to prevent alias-expansion amplification, copies regular files to a private staging directory using bounded no-follow opens and owner-only file permissions, revalidates the staged manifest, then renames it into place. Invalid installed manifests are skipped by listing so one corrupt package does not block unrelated management; a corrupt package can still be removed. CLI uninstall removes all stored permission requests and grants before deleting the package. It does not execute package code, download packages, pull container images or grant permissions.

Initial package limits are 2,048 files, 8,192 directory entries, 256 MiB total size, a 1 MiB manifest and 32 directory levels. Symbolic links and unsupported filesystem entries are rejected.

```bash
# List installed components
cargo run --locked -p qwark-core -- components list

# Install a local component package
cargo run --locked -p qwark-core -- components install ./path/to/package

# Show dependencies before dependents
cargo run --locked -p qwark-core -- components order

# Uninstall a component (blocked if another component depends on it)
cargo run --locked -p qwark-core -- components uninstall component-id

# Show CLI help and version
cargo run --locked -p qwark-core -- --help
cargo run --locked -p qwark-core -- --version
```

### Local API endpoints

- `GET /`: bundled Qwark web workspace (public static shell; local account authentication required for API access).
- `GET /assets/app.css` and `GET /assets/app.js`: bundled interface assets.
- `GET /health`: the local Qwark Health web page.
- `GET /healthz`: unauthenticated JSON Core health endpoint for local supervision and probes.
- `GET /v1/auth/status`: reports whether first-run account setup is required.
- `POST /v1/auth/register`: creates the single local owner account on first launch.
- `POST /v1/auth/login`: signs in with the local username and password.
- `GET /v1/auth/me`: validates the HttpOnly session cookie and refreshes the CSRF token.
- `POST /v1/auth/logout`: revokes the current session.
- `GET /v1/components`: discovered and validated component manifests.
- `GET /v1/models`: imported model catalogue (metadata only).
- `POST /v1/models/import`: authenticated multipart GGUF upload (streamed to a temporary file, validated and copied into managed storage; 64 GiB request limit).
- `GET /v1/models/{model_id}/container`: current Core-process model-to-container association.
- `GET /v1/host/resources`: cached host CPU topology, memory and disk snapshot (refreshed in the background approximately every 2 seconds).
- `GET /v1/runtimes`: read-only Docker and Podman health status plus explicit capability flags.
- `GET /v1/inference/containers`: containers owned by the Core inference component.
- `POST /v1/inference/requests`: request approval to create a model container.
- `POST /v1/approvals/{approval_id}/approve`: approve a pending local inference action.
- `POST /v1/inference/requests/{approval_id}/execute`: execute the approved create request.
- `POST /v1/inference/containers/{container_id}/start/requests` and `/start/execute`: request approval and start an inference container.
- `POST /v1/inference/containers/{container_id}/stop/requests` and `/stop/execute`: request approval and stop an inference container.
- `POST /v1/inference/containers/{container_id}/remove/requests` and `/remove/execute`: request approval and remove an inference container.
- `GET /v1/conversations`, `POST /v1/conversations`, `GET /v1/conversations/{id}`, `PUT /v1/conversations/{id}` and `DELETE /v1/conversations/{id}`: persistent conversation management.
- `POST /v1/conversations/{id}/messages`: send a message and receive Server-Sent Events (`token`, `done`, `error` or `cancelled`); the response includes `X-QWARK-Request-ID`.
- `DELETE /v1/chat/requests/{request_id}`: cancel an active generation (requires the local session cookie and CSRF header).

The API rejects non-loopback Host and Origin values, caps request bodies at 16 KiB, limits concurrency and applies a 10-second timeout to ordinary handlers. Chat and inference start have a bounded 5-minute-30-second timeout; other Docker execution routes have a 75-second timeout. `GET /healthz` is unauthenticated for local supervision; `/health` serves the public local health page. `GET /v1/auth/status`, `POST /v1/auth/register` and `POST /v1/auth/login` are the only public authentication routes. Registration is allowed only until the first local owner account is created. Passwords are stored as PBKDF2-HMAC-SHA256 hashes (600,000 iterations, unique random salts). Successful registration/sign-in issues a 30-day opaque session in an HttpOnly, SameSite=Strict cookie; only its SHA-256 digest is stored in SQLite. `GET /v1/auth/me` rotates the CSRF token, and `POST /v1/auth/logout` revokes the current session. All other routes require the session cookie; non-safe methods also require `X-QWARK-CSRF`. Login attempts are rate-limited. See [Local account authentication](docs/architecture/local-authentication.md). This is not remote authentication and does not make LAN, reverse-proxy or tunnel exposure safe.

The Docker adapter checks Engine availability, lists containers owned by the Core inference component, and creates containers from immutable image digests using a restrictive profile. The public API exposes only the inference workload lifecycle; generic component container lifecycle is not exposed. The built-in `qwark-core-inference` component has a scoped `container_management` grant so the Core can manage its own workload, but every create, start, stop and remove action still requires a separate, one-time operator approval. Approval tickets expire within 15 minutes, are bound to the exact operation payload and are consumed once. The queue is capped at 1,024 pending tickets globally and 32 per component, with per-minute request limits.

The API's create flow accepts a model ID and a validated `WorkloadProfile`, returns an approval ticket, and requires the same profile and model ID when executing that ticket. Start, stop and remove each have separate request and execution routes. The model path is resolved from the Core-managed catalogue and is never accepted from the HTTP request. The controller reserves CPU, memory and PID resources before creation and persists a pending create intent in SQLite before calling Docker. Once Docker returns a container ID, one SQLite transaction replaces that intent with the managed-container record and its resource reservation. The reservation is released after successful removal. On startup, it reconciles durable records against Docker and restores reservations for containers that still exist. If Docker is unavailable, it conservatively retains the durable records and reservations rather than assuming containers disappeared. Missing containers are removed from the registry; duplicate model ownership is left unavailable rather than guessed. Verified inference endpoints are deliberately not reused across Core restarts: an approved start operation must re-inspect the container and re-establish its loopback endpoint before chat can use it.

The inference container uses Docker network mode `none`, a single model file mounted read-only at `/model.gguf`, no published ports, a read-only root filesystem, dropped capabilities, `no-new-privileges`, a non-root user and CPU/RAM/PID limits. The server listens only on `127.0.0.1:8080` inside the container. A fixed `/qwark-stdio-proxy` helper in the immutable image carries HTTP bytes through `docker exec`; Core exposes a random host-side listener bound only to `127.0.0.1` and closes it on stop/removal. The container has no external network interface or egress route. A pinned CPU llama.cpp image recipe and real-GGUF integration test are now included in CI; the image remains a candidate until that test passes and an immutable production digest is published. CI also builds a minimal, non-production fixture image to exercise the real Docker security profile, model mount, no-network/no-port configuration, readiness, streamed and non-streamed chat, restart, stop, proxy shutdown and removal. The fixture validates the Core/Docker transport and lifecycle path; the separate reference-image test validates actual GGUF loading and API interoperability, not inference quality or performance. The Core polls readiness for up to five minutes after start and only then makes the verified loopback endpoint available to chat.

The JSONL audit log has monotonically increasing sequence numbers and SHA-256 hash chaining. Audit records include a digest of the exact approved payload without storing raw arguments. Grants are reloaded under a cross-process file lock immediately before dispatch, so revocation after approval blocks execution. Pending approval challenges are discarded when the process exits. Managed-container ownership, model associations and resource reservations are persisted and reconciled at startup. If the Core exits after Docker creates a container but before the final registry write, startup recovery searches for the exact Qwark component and one-time approval labels and atomically finalizes the pending record. If Docker is unavailable or the lookup is ambiguous, the intent is retained and its resource capacity is conservatively reserved. Startup also removes only inference networks that pass exact Qwark ownership/policy validation and have an explicit empty Docker attachment map; malformed, foreign, attached or uninspectable networks are left untouched. Real-Docker Linux CI now verifies both empty owned-network cleanup and a fixture-backed inference lifecycle: create, readiness, streamed and non-streamed chat, restart, stop and removal. Abrupt Core-process interruption after Docker create is now covered by a Docker-backed CI test that reopens the same SQLite database and verifies reconciliation. Concurrent network attachment, cancellation, actual model-engine behavior and Windows Docker Desktop remain to be tested. The active audit file rotates into ordered 64 MiB segments, and verification streams the segments as one continuous hash chain. Legacy records written before hash chaining form an unverified prefix. The audit chain is not externally anchored and cannot detect deletion of the entire tail.

Container creation currently requires a locally available image pinned by SHA-256 digest. Docker receives a `--` option terminator before the image. Every container receives `qwark.managed`, `qwark.component` and unique `qwark.approval` labels; list operations filter by owner and every start/stop/remove operation verifies the component label with `docker inspect`. Timed-out create calls attempt bounded recovery using the unique approval label. Docker is invoked only through an absolute executable path, with inherited environment and stdin cleared and the `default` context forced. Generic component workloads use disabled networking, a read-only root filesystem, dropped Linux capabilities, `no-new-privileges`, a non-root numeric user, fixed CPU/memory/PID/file-descriptor limits and only a restricted temporary filesystem. The inference workload is the controlled exception: it receives exactly one read-only managed model mount and runs with Docker network mode `none`, without a container network interface or published ports. Core reaches its container-local loopback through a fixed `docker exec` stdio helper and a random host-side listener bound only to `127.0.0.1`. No arbitrary host mounts or privileged mode are exposed. Docker CLI calls have a 30-second timeout and bounded output; the Core applies a separate five-minute readiness deadline after starting inference. Container JSON logs are rotated at 10 MiB per file with at most three files. This is a hardened starting profile, not a complete sandbox; daemon access and the host kernel remain trusted parts of the security boundary.

The core includes a configurable `ResourceManager` for atomic resource reservations. The `RuntimeController` reserves requested resources before container creation, releases them if creation fails, retains the lease for the container's lifetime, and releases it after successful removal. Starting a container requires a lease tracked by the current core instance; after a restart, unknown containers cannot be started until resource reconciliation is implemented. Docker applies per-container CPU, memory and PID limits. Storage is accounted for but no Docker storage quota is configured; GPU-memory limits are rejected by this adapter. The local API initializes capacity once at startup from detected CPU threads and available memory, reserving headroom for the OS, UI and Core. Active leases are held in memory while the Core runs, but managed-container records and requested resource vectors are persisted in SQLite; startup reconciliation checks the Docker containers and reconstructs leases for containers that still exist. If Docker is unavailable, durable reservations are conservatively retained. A separate `HostResourceProvider` reports system CPU topology, memory totals/usage/availability and mounted disk capacity through `GET /v1/host/resources`. Snapshots are collected off the async request path and cached for approximately 2 seconds. The collector avoids enumerating every host process because process telemetry is not needed here. It does not report CPU utilization, GPU presence or VRAM; these fields are deliberately not inferred. This is periodic telemetry, not a real-time streaming feed.

## Responsiveness and performance

A few low-risk measures are already in place:

- Host telemetry is collected on a blocking worker and cached for approximately 2 seconds; API reads normally return the cached snapshot rather than enumerating host resources on every request.
- The host collector refreshes CPU topology and memory without enumerating every process.
- Runtime health probes run in the background; the API reads the latest snapshot rather than launching Docker/Podman probes per request.
- Chat generation offloads synchronous SQLite operations from Tokio workers, uses a direct model lookup and loads only the latest bounded conversation context.
- The managed inference adapter reuses its HTTP client and connection pool for each active loopback endpoint.

These are responsiveness safeguards, not performance benchmarks. Chat streams OpenAI-compatible SSE tokens through the Core to the API client. The API returns an `X-QWARK-Request-ID` and supports explicit cancellation through `DELETE /v1/chat/requests/{request_id}`; disconnecting an SSE client also cancels the upstream generation. The Core currently admits at most two concurrent chat generations and returns HTTP 429 when both slots are occupied, preventing unbounded GPU/KV-cache pressure while a VRAM-aware scheduler is still pending. No measured TTFT, tokens/second, GPU utilization or VRAM-aware scheduling is available yet. Prompt/RAG compression must be tokenizer-aware and evaluated for answer quality; naive text deduplication can remove meaningful context. GPU concurrency and dynamic batching should be introduced only with per-model VRAM budgets, bounded queues, cancellation and backpressure.

## Runtime monitoring

The Core starts one background runtime monitor when the API router is created. It probes each registered runtime at startup and every 15 seconds thereafter, with an independent three-second deadline per runtime. `GET /v1/runtimes` returns the latest completed snapshot and does not launch runtime processes itself. Health-state transitions are written to the Core tracing log; a change in reported runtime details (including a detected version change) is logged separately. Monitoring is read-only and never starts, stops or repairs a runtime. The first snapshot may be empty briefly while the initial probe is running.

## Runtime configuration

The core reads `./qwark-runtime.json` at startup. Set `QWARK_RUNTIME_CONFIG` to an absolute path to use another file. If the default file is absent, Qwark uses its built-in platform-specific executable candidates. The JSON file accepts `docker_executable`, `podman_executable` and optional `inference_image`; configured executable paths must be absolute and `inference_image` must be pinned by a valid SHA-256 digest. The image is selected by Core configuration, not by an API caller. The API accepts only a bounded resource preset. Unknown fields, symlinks, non-regular files and files larger than 16 KiB are rejected. The configuration is read-only at runtime: edit the file and restart Qwark to apply changes. Runtime health responses also expose a stable `diagnostic` code (for example `executable_not_found`, `executable_permission_denied`, `daemon_unavailable`, `probe_timeout` or `invalid_runtime_response`) alongside human-readable detail; these codes are diagnostic hints, not proof that the daemon is safe or authorized.

Example:

```json
{
  "docker_executable": "C:\\Program Files\\Docker\\Docker\\resources\\bin\\docker.exe",
  "podman_executable": "C:\\Program Files\\RedHat\\Podman\\podman.exe"
}
```

On Linux, use paths such as `/usr/bin/docker` and `/usr/bin/podman`. Omit either key to retain built-in discovery for that runtime. Qwark never resolves runtime executables through the inherited `PATH`.

## Roadmap

The initial local-workspace foundation is in place: the Rust Core, loopback web UI, single-owner authentication, GGUF catalogue/import, persistent conversations, SSE chat and cancellation, local backups, optional TOTP, approval-controlled Docker inference lifecycle, resource reservations and startup reconciliation are implemented. The next milestone is to make the inference path reproducible and reliable on real machines before expanding Qwark into document memory or an extensible agent platform.

### Phase 1 — Complete and validate local inference

1. Validate durable create-intent recovery and empty-network cleanup on real Docker installations, including interrupted creates, unavailable daemons, ambiguous labels and concurrent network attachment.
2. Publish and maintain a reference inference image pinned by an immutable SHA-256 digest.
3. Extend the live Docker suite with interrupted-create recovery, cancellation, ownership-negative cases, concurrent network attachment and Windows Docker Desktop; validate the maintained image against a real GGUF model.
4. Exercise the supported Docker Desktop workflow on Windows as well as native Docker Engine on Linux.
5. Verify resource reservations and startup reconciliation under Docker-unavailable, host-capacity-change and interrupted-operation scenarios.
6. Measure real TTFT, tokens/second, memory/VRAM use and cancellation latency before introducing scheduling optimizations.

A successful CI build or fixture-backed lifecycle test is not sufficient to call this phase complete. The maintained reference image and real-model end-to-end tests are release gates; until then, managed inference must remain labelled experimental.

### Phase 2 — Harden local operations and distribution

1. Enforce that backup restore only runs while the Core is stopped, rather than relying solely on operator instructions.
2. Add encrypted backup export, retention controls and a tested recovery workflow.
3. Add clean install/upgrade/uninstall flows, platform packaging and release smoke tests on clean Windows and Linux machines.

Completed in the current Core:
- Restrictive Windows ACL handling for private application data, backups, logs and other sensitive files; Unix permissions remain restricted.
- Persistent login throttling stored in SQLite, so failed-login history survives Core restarts.

### Phase 3 — Add document memory and RAG

1. Design the separate Memory service and its versioned API.
2. Implement encrypted workspace storage and OS-backed key management; do not fall back silently to plaintext key files.
3. Add bounded document ingestion, parsing, chunking, indexing and embeddings.
4. Add workspace-scoped retrieval with source validation and citations enforced by the Core.
5. Integrate retrieved context into chat with explicit token budgets, cancellation and observability.
6. Add end-to-end tests proving that inference cannot access the document vault and that workspace boundaries are enforced.

See [Local AI Platform — Phase 1 Architecture](docs/local-ai-platform.md) and [Container-first runtime architecture](docs/container-architecture.md) for the service boundaries and security contract.

### Phase 4 — Resume tools, skills and integrations

1. Finalize versioned manifests and compatibility contracts for tools, skills and integrations.
2. Implement a provider-neutral execution interface with explicit permissions, operator approvals and audit events.
3. Add controlled runtime adapters incrementally: Docker first, then Podman, native processes or VMs only where their isolation and lifecycle contracts are equivalent.
4. Add package provenance, signature/checksum verification, dependency resolution and safe update/removal workflows.
5. Integrate external services such as GitHub only through explicit user-authorized connectors.

Tool and skill execution is not part of the current working chat path. Installing a manifest does not mean its code is executable.

### Phase 5 — Performance and product maturity

1. Establish representative model/context benchmarks and publish reproducible results.
2. Add token-budget-aware context selection, bounded queues, backpressure and per-model concurrency controls.
3. Evaluate VRAM-aware admission and dynamic batching against measured latency and answer quality.
4. Improve accessibility, settings, diagnostics and UI lifecycle behavior.
5. Expand platform support and document stable extension APIs before promising a public plugin ecosystem.

**Development priority:** finish and validate the local inference experience first, then build encrypted document memory/RAG, and only then resume general-purpose tool/skill execution.
## Contributing

Feedback on the architecture, plugin proposals and contributions are welcome. Development conventions and contribution guidelines will be documented alongside the first functional release.

## License

The repository is distributed under the MIT License; see [LICENSE](LICENSE). Review third-party dependency and asset licensing before packaging a release.
