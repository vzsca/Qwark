# Local AI Platform — Phase 1 Architecture

## Purpose

The first product milestone is a usable local AI application, comparable in broad workflow to LM Studio plus AnythingLLM:

- install and manage local models;
- start and stop a local inference engine on demand;
- chat with a selected model;
- stream responses;
- keep conversations and settings across restarts;
- expose a documented local API for the UI and future integrations.

The repository name is provisional and is not a product-brand decision.

This phase deliberately does not implement tool execution, skills, Docker orchestration, VMware control, remote agents or autonomous workflows. Those features depend on a reliable model/chat foundation and must not complicate its first release.

## Architecture decisions

### Keep the Rust Core

Keep the existing Rust Core as the application backend and control plane. Preserve and reuse its component registry, permission store, audit log, host telemetry and runtime discovery where appropriate.

Do not make the browser UI call inference engines directly. The UI communicates with the Core; the Core owns model metadata, engine lifecycle, conversation persistence and request routing.

### Separate models from inference engines

A model is an artifact with metadata (format, source, size, digest, license and capabilities). An inference engine is a program or service that loads and executes a model.

They are separate entities:

- one engine can support many models;
- a model can be supported by more than one engine;
- engine-specific launch parameters must not become model identity;
- the chat layer depends on a provider-neutral inference interface, not a specific engine.

The first local engine adapter should target a maintained llama.cpp server interface and GGUF models. This is an initial implementation choice, not a permanent engine lock-in. Additional adapters can be added later without changing conversation storage or UI contracts.

### Use a provider-neutral inference contract

The Core should define an internal async inference contract covering:

- enumerate or validate supported model configurations;
- start, inspect and stop an engine instance;
- report readiness and engine capabilities;
- submit chat messages with inference settings;
- stream text deltas and a final completion/error event;
- cancel an in-flight generation.

Capabilities such as streaming, vision, tool calling, embeddings and context limits must be explicit metadata. The Core must not assume a model supports a capability merely because an engine supports it.

### Persist application state locally

Use a versioned application data directory, independent from the current working directory. It should contain:

- a small SQLite database for conversations, messages, model records, settings and schema migrations;
- a model directory for large model artifacts;
- engine logs and diagnostic state with bounded retention.

Do not store model binaries in SQLite. Do not treat the repository's existing components directory as model storage.

Database migrations must be explicit and tested. Conversation writes should be transactional. Model files should be written to temporary files and atomically moved into their final location only after validation.

### Keep the first UI independent

The first UI can be a local web application served by the Core. Its framework is a separate implementation decision; it must consume documented API contracts and must not contain engine-specific logic.

The UI must remain usable when no model is loaded. Model download, engine startup and generation should be visible asynchronous operations with clear progress and errors.

## First vertical slice

Deliver this in small, testable increments:

1. **Application state:** resolve a stable per-user data directory, create the SQLite database and run migrations.
2. **Model catalogue:** register local model artifacts and expose list, inspect, import and remove operations. Prevent path traversal, symlink/reparse-point escapes and accidental deletion outside the model directory.
3. **Engine lifecycle:** configure the first llama.cpp server adapter, validate its executable and model path, launch it as a managed child process, detect readiness, collect bounded logs and stop it cleanly.
4. **Chat API:** persist conversations and messages; submit a conversation to the selected model; stream deltas and terminal events; support cancellation and report engine failures.
5. **UI:** model library, engine status, chat view, conversation history and basic inference settings.
6. **Packaging and startup:** launch the Core and UI as one application, with the Core available at user login/startup only after the normal installer and opt-in startup configuration exist.

A milestone is not complete merely because endpoints compile. It needs automated tests for persistence, path validation, engine failure/timeout, cancellation and streaming, plus a manual end-to-end test against a real local inference engine.

## Initial API surface (proposal)

All API routes except basic health and one-time session pairing require a local operator session. Non-safe methods additionally require a per-session CSRF token and request-origin protection. See [Local operator sessions](architecture/operator-sessions.md) for the implemented pairing/session contract. The existing read-only API must not be silently converted into an unauthenticated management API.

- GET /v1/models: registered model metadata and availability.
- POST /v1/models/import: register or import a local model artifact.
- DELETE /v1/models/{model_id}: remove a model only after validating that its file is managed by the application.
- GET /v1/engines: engine adapters, capabilities and health.
- POST /v1/engines/{engine_id}/start: start a compatible model.
- POST /v1/engines/{engine_id}/stop: stop a managed engine instance.
- GET /v1/conversations: list conversations.
- POST /v1/conversations: create a conversation.
- GET /v1/conversations/{id}: read a conversation and its messages.
- POST /v1/conversations/{id}/messages: submit a user message and stream assistant events.
- POST /v1/generations/{id}/cancel: cancel an active generation.

These routes are a design contract, not implemented endpoints. Exact request/response schemas and the streaming protocol must be specified alongside each implementation.

## Security requirements

- Bind the local service to loopback by default; never expose it on the LAN by default.
- Require an authenticated local operator session for API access (implemented); keep pairing loopback-only and one-time.
- Validate Host and Origin, use CSRF protection for browser-originated mutations and reject unexpected content types.
- Treat model files, model metadata, downloaded content and engine output as untrusted input.
- Validate all model paths against the canonical managed model root; reject symlinks/reparse points and avoid following attacker-controlled paths.
- Launch engines without a shell, with an explicit executable path, a minimal environment, bounded output, startup/shutdown deadlines and process-tree cleanup.
- Never pass arbitrary model-supplied arguments to the operating system.
- Keep secrets out of logs and database diagnostics.
- Make downloads bounded, cancellable and integrity-checked when a trusted digest is available. Display source and license information; do not imply that a model license is automatically permissive.
- Keep inference and model downloads off the UI request thread. Bound concurrent downloads and generations.

## Inference performance backlog (planned)

These optimizations are intentionally deferred until the basic container-backed chat and document RAG workflows are functional and measurable. They are roadmap items, not implemented capabilities.

- [ ] **Establish performance baselines:** measure time-to-first-token (TTFT), prompt-processing time, generation throughput (tokens/s), queue wait time, peak VRAM and per-request memory use across representative models and context lengths.
- [ ] **Reduce redundant context:** deduplicate retrieved RAG chunks, remove repeated metadata and trim irrelevant overlap before building the final prompt. Preserve source text and citations; make transformations observable and testable.
- [ ] **Add token-budget-aware context selection:** prioritize relevant conversation and retrieval content under the model's actual context limit. Avoid lossy semantic rewriting by default.
- [ ] **Evaluate optional semantic prompt compression:** benchmark quality and latency against the uncompressed prompt; keep it configurable and bypass it when its own processing cost exceeds the benefit.
- [ ] **Build an asynchronous inference scheduler:** bounded request queues, cancellation, backpressure and per-model concurrency limits.
- [ ] **Add VRAM-aware admission control:** account for model residency, context/KV-cache estimates and concurrent generations; reject or queue work before memory pressure destabilizes the engine.
- [ ] **Evaluate dynamic batching:** improve aggregate throughput while measuring its impact on individual-request TTFT and latency.
- [ ] **Expose performance telemetry:** report TTFT, tokens/s, queue time, context size and GPU/VRAM usage when the selected backend supports reliable measurements.

The Core remains responsible for global resource policy and workload limits. The Inference service owns prompt preparation and request scheduling; the Memory service owns document retrieval. RAG deduplication and token-budgeting happen after retrieval and before inference. GPU scheduling must be backend-capability-aware rather than assuming every engine exposes the same controls.

## Explicitly out of scope for Phase 1

- AI tool calling and execution;
- skills and plugin marketplace;
- Docker/Podman lifecycle orchestration;
- Exegol, ARTEX and other security-tool integrations;
- native arbitrary command execution;
- VMware and virtual-machine lifecycle management;
- multi-agent orchestration;
- remote model providers as a required feature;
- RAG/document ingestion as a release blocker.

The internal interfaces should leave room for these later capabilities, but Phase 1 should not implement empty abstractions for every future subsystem.

## Acceptance criteria

The first usable release must let a user, without manually opening a separate model application:

1. open the local AI application;
2. import or download a supported GGUF model;
3. see its metadata and storage footprint;
4. start the inference engine and see when it is ready;
5. create, rename and delete conversations;
6. chat with streamed output and cancel a generation;
7. close and reopen the application without losing conversations or model registrations;
8. stop the engine and release its resources;
9. diagnose a missing engine, invalid model, failed startup or interrupted generation from actionable UI errors and bounded logs.

The initial release should prove the Core-mediated container architecture end to end with one inference container and one isolated memory container before adding more providers or advanced orchestration.


## Container-first execution architecture (current direction)

The initial single-process inference proposal is superseded by the container-first architecture in [container-architecture.md](container-architecture.md). Docker is the first execution backend; the Core remains the only control plane and application gateway.

The application has three isolated responsibilities:

1. **Core (host process):** local UI/API, identity and operator session, policy enforcement, permission checks, approvals, encryption-key access, audit, persistent metadata, resource accounting, container lifecycle and request routing.
2. **Inference container(s):** model-serving runtime (initially llama.cpp server). Model artifacts are mounted read-only and only the selected model is exposed to the relevant instance. The current Docker transport uses a Core-created internal bridge and one ephemeral host port bound exclusively to `127.0.0.1`; arbitrary, wildcard and LAN-facing publications are forbidden. The Core is the only intended host-side client.
3. **Memory container(s):** document parsing, chunking, embedding/indexing and retrieval for imported files. Memory data is isolated from model-serving containers and scoped by workspace. The Core authorizes every operation and mediates access to sensitive content.

The model binary is not copied into the inference image. It remains in managed host storage and is mounted read-only into a short-lived or managed inference container. Imported user documents and their derived indexes are stored separately from model artifacts.

### Security and storage invariants

- Neither service container can address the other directly. All cross-service workflows are mediated by the Core.
- No service container publishes a port to the LAN or host interface. Use a private, per-application Docker network and explicit Core-to-service routing.
- Containers run as non-root where supported, with read-only root filesystems, dropped capabilities, no-new-privileges, bounded CPU/memory/PIDs, and only narrowly scoped mounts.
- The Core owns the permission policy. Inference and memory services do not decide whether a user is allowed to access a model, workspace or document.
- Encrypt imported originals and sensitive derived memory data at rest. Keys are held by the Core through an OS-backed secret store where available; do not put master keys in images, environment variables, logs, SQLite settings or source control. The Core must authorize and broker decryption for each operation. Document the threat boundary: a compromised service can access plaintext currently supplied to it.
- SQLite transactions protect metadata consistency; cross-process file locks protect filesystem workflows; per-resource lifecycle locks prevent conflicting start/stop/import/delete operations. These mechanisms solve different races and must not be substituted for one another.
- A container is not a security boundary against a hostile Docker daemon administrator or host root. State this limitation explicitly.
- Docker actions continue to require the existing permission grant and one-time approval boundary where the operation is privileged or destructive. Routine inference requests use narrowly scoped service permissions and do not request Docker-management permission from the model.

### Revised implementation order

1. Finalize storage layout and encryption/key-management boundary.
2. Harden the Core's Docker controller and define a typed container profile for inference and memory services.
3. Launch a minimal inference container, mount one managed GGUF model read-only, wait for health, proxy a test completion through the Core, then stop it.
4. Launch a separate memory container with a distinct data volume and workspace-scoped import/index/search contract.
5. Add Core-mediated chat + retrieval orchestration, streaming, cancellation and auditable access checks.
6. Build the UI on the Core API, then add downloads, multiple models, multiple workspaces and resource scheduling.

Do not expose generic arbitrary Docker create specs to the UI or model. The Core constructs container profiles from validated configuration and approved capabilities.
