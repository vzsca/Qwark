# Software IA Container

> A local-first, modular platform for orchestrating AI models, tools, skills and execution environments.

**Project status:** SIC is an early Rust-core foundation, not yet a usable end-user AI application. The loopback API uses one-time local operator pairing and short-lived bearer sessions; the current HTTP surface is limited to health, component/model listings, host telemetry and runtime status. The repository also contains GGUF import, persistent conversation storage, component management, permission/approval controls and a hardened Docker inference-container lifecycle path. Chat, RAG, the desktop/web UI and end-to-end inference orchestration are not yet exposed as a complete workflow.

## Vision

Software IA Container (SIC) aims to provide one application and control plane where users can build their own AI environment: choose any compatible model or provider, add the tools and skills they want, and run each component in an appropriate execution environment.

SIC must not mandate a specific AI provider, model, tool catalogue or runtime. It should work as a personal local setup and remain extensible enough for other users and community integrations.

The core and user interface should remain available while models, tools and execution environments are started only when needed. The local inference runtime and document-memory service are separate Docker workloads by default. The Core is the only control plane and communication gateway between them. Other tools and integrations may use Docker, Podman, native processes or VMs when their requirements justify it.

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
         Private Docker network (Core-mediated)
                 /                       \
       Inference container          Memory container
       llama.cpp / engine           parsing / indexing
              |                     embeddings / RAG
       read-only model mount               |
              |                     isolated data volume
       Managed GGUF files          encrypted workspace data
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

A local model is loaded by an inference engine running in its own Docker container. Model files remain in managed host storage and are mounted read-only into that container. The Core starts/stops the container, enforces resource limits and proxies all inference traffic. Imported documents, their extracted text and indexes belong to a separate memory container and isolated data store; inference containers never mount the document store. A remote model does not require a local container.

### 4. Tools, skills and plugins

SIC distinguishes three concepts:

| Type | Responsibility |
|---|---|
| **Tool** | An executable capability that performs an action, such as calling an API, interacting with a repository or running a command in an authorized environment. |
| **Skill** | Structured instructions, capability descriptions and workflow definitions. A skill can use one or more tools. |
| **Plugin / integration** | A package that makes capabilities available to SIC through a manifest, configuration, adapter, dependencies and potentially tools or skills. |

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
| **Podman** | Detected through a read-only health probe; workload lifecycle is not implemented yet. |
| **Native process** | For components that require host access or have no suitable image; subject to stricter permissions. |
| **Virtual machine** | For workloads requiring stronger system-level isolation or a different operating system. |
| **Remote service** | For APIs and models hosted outside the machine. |

The core must not depend directly on one engine. Runtime adapters should expose a common lifecycle contract while preserving the specific capabilities and limitations of each technology.

**Default policy:** use a container when appropriate; allow native processes only when necessary and explicitly authorized; use a VM when system-level isolation is justified. The selected runtime and its limitations must be visible to the user.

### 6. Component manifest

Every installable component should declare its metadata in a versioned manifest. The initial schema is YAML and uses `sic/v1`.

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

The inference and memory containers are distinct trust domains. They do not communicate directly and neither receives unrestricted access to the other's files. The Core mediates every request, authorizes workspace/model scope, brokers decryption and validates returned source identifiers. Container ports remain unpublished; services communicate over a private Docker network. Imported originals and sensitive derived memory data are encrypted at rest using keys controlled by the Core and held through an OS-backed secret store where available. SQLite transactions, cross-process filesystem locks and per-resource lifecycle locks protect different consistency boundaries. Docker daemon access remains highly privileged; container isolation does not protect against host root or a compromised daemon. See [Container-first runtime architecture](docs/container-architecture.md) for the detailed security and data-flow contract.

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
| Rust core and local API | Loopback API; one-time local operator pairing, 12-hour in-memory sessions, bearer authentication and CSRF checks for non-safe methods; component catalogue refreshed every 2 seconds; cached host telemetry and runtime status |
| Local application state | Per-user data directory, SQLite schema migration v1, GGUF model catalogue/import, persistent conversations/messages and JSON settings; chat service exists but is not API-wired. Chat generation moves SQLite work to blocking workers and reads only bounded recent history |
| Permission policy | Persistent grants are separate from manifest requests; the Core reconciles requests with the live catalogue and removes grants for removed or no-longer-declared permissions |
| Docker adapter | Absolute executable path, minimal environment allowlist, inspected default context, rejection of remote endpoints, explicit local endpoint pinning, restrictive creation, owner labels and ownership checks on every lifecycle mutation |
| User interface | Not started |
| Component registry and manifest | Initial `sic/v1` schema, local discovery and declared dependencies |
| Component manager | Controlled local installation, listing, dependency ordering and protected uninstall |
| Runtime abstraction | Docker and Podman discovery, persisted executable configuration, 15-second background health monitoring, transition logs and deterministic healthy-runtime selection; Docker lifecycle only |
| Docker orchestration | Internal Docker lifecycle adapter and approval controller; not exposed through the CLI or HTTP API |
| Podman adapter | Read-only health discovery implemented; container lifecycle and controller integration are not implemented |
| Native / VM adapters | To be evaluated and implemented incrementally |
| Model adapters | To be designed |
| Tool and skill execution | To be specified |
| Permissions and isolation | Transactional, cross-process-locked grants; startup and live-catalogue reconciliation; stale component and undeclared grants are revoked; bounded random-ID approval queue; hash-chained audit records; internal-only runtime controller; no UI/API/AI-dispatch integration |
| Resource management | Host CPU topology, memory and disk telemetry; internal controller reserves resources around Docker create/remove; Docker applies CPU, RAM and PID limits; no GPU telemetry, persistent leases, startup reconciliation or storage quota |
| Inference performance | Reusable HTTP client/connection pool per local endpoint; no streaming or benchmarked TTFT/throughput yet. Backlog: prompt/RAG deduplication and token budgeting, bounded asynchronous scheduling, VRAM-aware concurrency and dynamic batching |
| Tests, documentation and examples | Initial unit tests, CI, architecture documentation and a skill example |

## Building and running

Install Rust 1.89 or newer, then run these commands from the repository root. Regenerate and commit `Cargo.lock` whenever workspace dependencies change:

```bash
cargo generate-lockfile
cargo fmt --all -- --check
cargo check --locked --workspace
cargo test --locked --workspace
```

Start the local API:

```bash
cargo run --locked -p sic-core
```

The API binds to `http://127.0.0.1:4317`. Components are discovered from immediate subdirectories of `./components` relative to the current working directory, or from the absolute path configured by `SIC_COMPONENTS_DIR`; each contains `component.yaml` or `component.yml`. The catalogue is refreshed in the background every 2 seconds, so successful CLI installs and removals become visible without restarting the Core.

The `examples/hello-skill` directory demonstrates the manifest format but is not installed or loaded automatically.

### Component CLI

The component manager installs a local package directory containing `component.yaml` or `component.yml`. It validates the manifest and declared dependencies, rejects YAML anchors and aliases to prevent alias-expansion amplification, copies regular files to a private staging directory using bounded no-follow opens and owner-only file permissions, revalidates the staged manifest, then renames it into place. Invalid installed manifests are skipped by listing so one corrupt package does not block unrelated management; a corrupt package can still be removed. CLI uninstall removes all stored permission requests and grants before deleting the package. It does not execute package code, download packages, pull container images or grant permissions.

Initial package limits are 2,048 files, 8,192 directory entries, 256 MiB total size, a 1 MiB manifest and 32 directory levels. Symbolic links and unsupported filesystem entries are rejected.

```bash
# List installed components
cargo run --locked -p sic-core -- components list

# Install a local component package
cargo run --locked -p sic-core -- components install ./path/to/package

# Show dependencies before dependents
cargo run --locked -p sic-core -- components order

# Uninstall a component (blocked if another component depends on it)
cargo run --locked -p sic-core -- components uninstall component-id

# Show CLI help and version
cargo run --locked -p sic-core -- --help
cargo run --locked -p sic-core -- --version
```

### Initial API endpoints

- `GET /health`: service health.
- `GET /v1/components`: discovered and validated component manifests.
- `GET /v1/models`: imported model catalogue (metadata only).
- `GET /v1/host/resources`: cached host CPU topology, memory and disk snapshot (refreshed in the background approximately every 2 seconds).
- `GET /v1/runtimes`: read-only Docker and Podman health status plus explicit capability flags; unavailable runtimes are reported without failing the endpoint.

The API rejects non-loopback Host and Origin values, caps request bodies at 16 KiB, limits concurrency and applies a 10-second handler timeout. `GET /health` is unauthenticated for local supervision. `POST /v1/session` exchanges a one-time pairing code printed by the foreground Core for a 12-hour in-memory bearer session and CSRF token. All other routes require the bearer token; non-safe methods also require `X-SIC-CSRF`. `DELETE /v1/session` revokes the current session. Pairing is loopback-only and rate-limited. See [Local operator sessions](docs/architecture/operator-sessions.md). This is not remote authentication and does not make LAN, reverse-proxy or tunnel exposure safe.

Docker lifecycle methods are not exposed through the HTTP API. The adapter can check Docker Engine availability, list containers, create containers with a fixed restrictive profile, and start, stop or remove a container by ID. A runtime-neutral `ContainerRuntimeAdapter` contract keeps the lifecycle API independent of Docker. Creation and lifecycle operations require an explicitly granted `container_management` permission. A manifest request never grants a permission automatically. The persistent permission store records component-scoped requests, grants and revocations. CLI uninstall removes the component's permission records before deleting its package; permission approval and runtime dispatch are not exposed through the CLI or HTTP API.

The core provides a JSONL audit log with monotonically increasing sequence numbers and SHA-256 hash chaining, a bounded in-memory approval queue and an internal `RuntimeController`. Runtime mutations require an existing `container_management` grant and a separate explicit approval. Approval summaries show the validated image, name, command and resource limits; tickets expire within 15 minutes, use random identifiers, are bound to the exact operation payload, and can be consumed once. The queue is capped at 1,024 pending tickets globally and 32 per component, with additional per-minute request limits. Audit records include a SHA-256 digest of the exact approved payload without storing raw arguments. Grants are reloaded under a cross-process file lock immediately before dispatch, so revocation after approval blocks execution. Pending approvals are lost when the process exits. Audit files remain capped at 64 MiB and require explicit archival; legacy records written before hash chaining form an unverified prefix.

The controller, approval queue and raw runtime lifecycle methods are restricted to the crate's trusted in-process boundary; permission mutation is not available to external component code. The controller is not wired to startup, the CLI, HTTP API or AI/tool dispatcher. Actor identities remain caller-supplied inside that trusted boundary and are not an authentication mechanism. The audit chain detects modification/reordering within its chained portion, but is not externally anchored and cannot detect deletion of the entire tail.

Container creation currently requires a locally available image pinned by SHA-256 digest. Docker receives a `--` option terminator before the image. Every container receives `sic.managed`, `sic.component` and unique `sic.approval` labels; list operations filter by owner and every start/stop/remove operation verifies the component label with `docker inspect`. Timed-out create calls attempt bounded recovery using the unique approval label. Docker is invoked only through an absolute executable path, with inherited environment and stdin cleared and the `default` context forced. It disables networking, uses a read-only root filesystem, drops all Linux capabilities, enables `no-new-privileges`, runs as a non-root numeric user, and applies fixed CPU, memory, PID and file-descriptor limits. Only a restricted temporary filesystem is writable. Host mounts, published ports and privileged mode are not exposed by this initial API. Docker CLI calls have a 30-second timeout and bounded output. Container JSON logs are rotated at 10 MiB per file with at most three files. This is a hardened starting profile, not a complete sandbox; daemon access and the host kernel remain trusted parts of the security boundary.

The core includes a configurable `ResourceManager` for atomic resource reservations. The `RuntimeController` reserves requested resources before container creation, releases them if creation fails, retains the lease for the container's lifetime, and releases it after successful removal. Starting a container requires a lease tracked by the current core instance; after a restart, unknown containers cannot be started until resource reconciliation is implemented. Docker applies per-container CPU, memory and PID limits. Storage is accounted for but no Docker storage quota is configured; GPU-memory limits are rejected by this adapter. Capacity is caller-supplied, leases are in-memory and are not reconciled after a core restart. A separate `HostResourceProvider` reports system CPU topology, memory totals/usage/availability and mounted disk capacity through `GET /v1/host/resources`. Snapshots are collected off the async request path and cached for approximately 2 seconds. The collector avoids enumerating every host process because process telemetry is not needed here. It does not report CPU utilization, GPU presence or VRAM; these fields are deliberately not inferred. This is periodic telemetry, not a real-time streaming feed.

## Responsiveness and performance

A few low-risk measures are already in place:

- Host telemetry is collected on a blocking worker and cached for approximately 2 seconds; API reads normally return the cached snapshot rather than enumerating host resources on every request.
- The host collector refreshes CPU topology and memory without enumerating every process.
- Runtime health probes run in the background; the API reads the latest snapshot rather than launching Docker/Podman probes per request.
- Chat generation offloads synchronous SQLite operations from Tokio workers, uses a direct model lookup and loads only the latest bounded conversation context.
- The managed inference adapter reuses its HTTP client and connection pool for each active loopback endpoint.

These are responsiveness safeguards, not performance benchmarks. Chat currently uses non-streaming OpenAI-compatible requests, so the interface would receive the answer only after generation completes. No measured TTFT, tokens/second, GPU utilization or VRAM-aware scheduling is available yet. Prompt/RAG compression must be tokenizer-aware and evaluated for answer quality; naive text deduplication can remove meaningful context. GPU concurrency and dynamic batching should be introduced only with per-model VRAM budgets, bounded queues, cancellation and backpressure.

## Runtime monitoring

The Core starts one background runtime monitor when the API router is created. It probes each registered runtime at startup and every 15 seconds thereafter, with an independent three-second deadline per runtime. `GET /v1/runtimes` returns the latest completed snapshot and does not launch runtime processes itself. Health-state transitions are written to the Core tracing log; a change in reported runtime details (including a detected version change) is logged separately. Monitoring is read-only and never starts, stops or repairs a runtime. The first snapshot may be empty briefly while the initial probe is running.

## Runtime configuration

The core reads `./sic-runtime.json` at startup. Set `SIC_RUNTIME_CONFIG` to an absolute path to use another file. If the default file is absent, SIC uses its built-in platform-specific executable candidates. The JSON file accepts only `docker_executable` and `podman_executable`; configured executable paths must be absolute. Unknown fields, symlinks, non-regular files and files larger than 16 KiB are rejected. The configuration is read-only at runtime: edit the file and restart SIC to apply changes. Runtime health responses also expose a stable `diagnostic` code (for example `executable_not_found`, `executable_permission_denied`, `daemon_unavailable`, `probe_timeout` or `invalid_runtime_response`) alongside human-readable detail; these codes are diagnostic hints, not proof that the daemon is safe or authorized.

Example:

```json
{
  "docker_executable": "C:\\Program Files\\Docker\\Docker\\resources\\bin\\docker.exe",
  "podman_executable": "C:\\Program Files\\RedHat\\Podman\\podman.exe"
}
```

On Linux, use paths such as `/usr/bin/docker` and `/usr/bin/podman`. Omit either key to retain built-in discovery for that runtime. SIC never resolves runtime executables through the inherited `PATH`.

## Roadmap

The first product milestone is a usable local AI application built around separate inference and memory containers, orchestrated by the Rust Core. See [Local AI Platform — Phase 1 Architecture](docs/local-ai-platform.md) and [Container-first runtime architecture](docs/container-architecture.md) for the scope, trust boundaries, data flows, encryption, permissions, locks and delivery sequence.

1. Establish persistent application state and a versioned SQLite schema.
2. Add a managed local model catalogue and safe model import/download.
3. Add a provider-neutral inference contract and the first llama.cpp/GGUF engine adapter.
4. Add persistent conversations, streaming chat and generation cancellation.
5. Build the local web interface for model management and chat.
6. Integrate the implemented local operator-session protocol with the UI, including secure credential handoff, logout and expiry handling.
7. Add document workspaces and RAG after the core chat workflow is reliable.
8. Add additional local and remote inference providers.
9. Resume tool/skill execution and hybrid runtime orchestration (Docker, Podman, native processes and VMs) incrementally.
10. Profile inference performance, then implement context deduplication/token budgeting and VRAM-aware asynchronous scheduling; evaluate semantic compression and dynamic batching only against measured quality, TTFT and throughput.

Existing Docker/Podman foundations remain in the Core, but expanding container orchestration is not the next milestone.

## Contributing

Feedback on the architecture, plugin proposals and contributions are welcome. Development conventions and contribution guidelines will be documented alongside the first functional release.

## License

The repository is distributed under the MIT License; see [LICENSE](LICENSE). Review third-party dependency and asset licensing before packaging a release.
