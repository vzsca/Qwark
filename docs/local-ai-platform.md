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

All state-changing routes require a local operator session and request-origin/CSRF protection before they are exposed. The existing read-only API must not be silently converted into an unauthenticated management API.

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
- Add an authenticated local operator session before adding mutating API routes.
- Validate Host and Origin, use CSRF protection for browser-originated mutations and reject unexpected content types.
- Treat model files, model metadata, downloaded content and engine output as untrusted input.
- Validate all model paths against the canonical managed model root; reject symlinks/reparse points and avoid following attacker-controlled paths.
- Launch engines without a shell, with an explicit executable path, a minimal environment, bounded output, startup/shutdown deadlines and process-tree cleanup.
- Never pass arbitrary model-supplied arguments to the operating system.
- Keep secrets out of logs and database diagnostics.
- Make downloads bounded, cancellable and integrity-checked when a trusted digest is available. Display source and license information; do not imply that a model license is automatically permissive.
- Keep inference and model downloads off the UI request thread. Bound concurrent downloads and generations.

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

The initial release should be useful with one supported local engine before additional providers, runtimes or advanced workspace features are introduced.
