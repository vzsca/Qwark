# Container-first runtime architecture

## Status

This document defines the target architecture for the local AI platform. It supersedes any earlier proposal to run the inference engine as a host child process or to combine model serving and document memory in one service container.

## Implementation status

The current codebase contains the Core, local API, SQLite application storage,
GGUF catalogue/import, permission and approval stores, audit log, runtime
discovery, and a Docker lifecycle adapter with ownership checks and baseline
container hardening.

The first executable policy foundation for the two application services is
also present in `qwark_core::workload`:

- typed workload kinds for Inference and Memory;
- logical data-source identifiers rather than caller-controlled host paths;
- strict image-digest and resource-limit validation;
- mandatory read-only root filesystem and no-new-privileges policy;
- rejection of privileged mode, host networking and all published container ports; inference uses a Core-owned host-loopback proxy carried through the fixed Docker exec stdio helper;
- role-specific data boundaries: Inference can only mount model artifacts
  read-only; Memory can only mount its vault read-write.

These profiles are currently validated policy objects. The model manager
also exposes a Core-owned, canonicalized model-directory resolver that
rechecks the directory and rejects a replaced symlink before a future bind
mount. The Docker adapter now has a typed argument builder for an Inference
profile and a post-create inspection validator. The builder enforces a
read-only model bind mount, resource limits, read-only root filesystem,
dropped capabilities, no-new-privileges and network isolation; it rejects
Memory profiles and unsafe model paths. The inspection validator checks the
effective Docker configuration, labels, resource limits and complete mount
set, and rejects deviations from the profile. A Docker adapter operation now creates the container in a stopped state,
recovers uniquely by approval label after a CLI timeout, inspects the effective
configuration, and removes a rejected container through the ownership-checked
non-force removal path. The typed runtime adapter now exposes this operation to the
runtime controller. The controller has a dedicated approval request and
execution path for Inference profiles, checks the exact approved profile,
rechecks the persistent permission grant, reserves CPU/RAM/PID resources,
and tracks the resulting container lease until removal. A controller test
covers approval matching and lease release. The controller resolves the
model mount directory through the Core-owned ModelManager at execution time
and accepts only the fixed `managed-models` logical source ID. This path is
not yet exposed by the public API or UI; the application does not yet launch
inference workloads. The temporary `network=none` setting
intentionally prevents service connectivity until a Core-owned private
network lifecycle and a cross-platform Core-to-container communication design
are implemented. There is no memory container,
encrypted vault, OS-backed key store, service protocol, or
per-model/per-workspace lifecycle lock in the running application yet.
Do not interpret the target architecture below as a claim that those features
are already operational.

The next implementation work is to expose the approved Inference lifecycle
through the local API and UI, design a cross-platform Core-to-Inference
communication channel, and implement the Core-owned private network lifecycle.
Memory remains blocked until encrypted vault storage and OS-backed key
brokering are available.

## System boundary

The Rust Core is the trusted control plane. It is the only service exposed to the local UI and the only component allowed to orchestrate the application containers.

```mermaid
flowchart TB
    UI[Local UI] -->|authenticated local API| CORE[Core / Rust]
    CORE --> POLICY[Permissions · approvals · audit]
    CORE --> META[(SQLite metadata)]
    CORE --> KEYS[OS-backed key store]
    CORE -->|Docker exec stdio tunnel| INFER[Inference container]
    CORE -->|private network · memory protocol| MEMORY[Memory container]
    MODELS[(Managed model artifacts)] -->|read-only mount| INFER
    VAULT[(Encrypted originals and memory data)] <-->|Core-authorized access| MEMORY
```

The diagram is a logical view: the Core brokers decryption and data access. The memory service must not receive an unrestricted host mount of the encrypted vault or a master encryption key.

## Responsibilities

### Core — host control plane

The Core owns:

- local API, UI session and request-origin/CSRF protection;
- operator identity and workspace ownership;
- permission evaluation, explicit approvals, audit and policy;
- encryption key access and data decryption authorization;
- model catalogue and model artifact lifecycle;
- workspace/document metadata and access-control metadata;
- Docker lifecycle, container health, resource reservations and per-resource locks;
- inference and memory request routing, streaming and cancellation;
- bounded logs and diagnostic events.

The Core never forwards arbitrary model-generated shell commands or arbitrary Docker arguments. It constructs container configurations from typed, versioned profiles.

### Inference container

The inference service runs a supported engine, initially llama.cpp server.

- Model artifacts live in Core-managed host storage, not in the container image.
- The selected model is mounted read-only into the inference container.
- The container receives only the model and configuration it needs.
- The service listens only on container loopback (`127.0.0.1:8080`). The container uses Docker network mode `none` and has no published ports. Core reaches the server through a fixed image helper invoked with `docker exec` and a host-side loopback proxy.
- The Core owns start/stop/restart, health checks, model selection, generation IDs, cancellation and resource limits.
- The inference service has no mount of the document vault and no network route to the memory service.
- Engine responses are untrusted data. The Core validates protocol framing and bounds response sizes and stream duration.

Multiple model instances may be supported later, each with a distinct container identity and resource lease.

### Memory container

The memory service is a separate capability, not a second model-serving runtime. It handles document processing and retrieval:

- parsing imported files;
- chunking and metadata extraction;
- embedding/index creation (embedding execution may later use a separately managed inference capability);
- workspace-scoped search and retrieval;
- returning source identifiers and bounded excerpts.

The memory service has its own encrypted persistent Docker volume and internal schema. It does not share the inference container's filesystem or model mount. It cannot choose a workspace or document scope on behalf of the user: the Core supplies an authorized scope with every request.

Imported originals, extracted text, chunks, embeddings and indexes live in the memory service's dedicated persistent Docker volume, separate from model storage and mounted only into memory containers. That volume is encrypted at rest with workspace-scoped data keys. The Core owns the master-key boundary and brokers short-lived workspace keys to the memory service only after authorization; the service keeps them in process memory only while needed. The inference container never mounts this volume and never receives its keys.

## Data flow

### Model import and inference

1. The user asks the Core to import a local GGUF file.
2. The Core validates the source, copies it into managed model storage, calculates a digest and records metadata.
3. On model start, the Core acquires the model lifecycle lock and reserves CPU, memory, disk and (when available) GPU memory.
4. The Core creates a typed inference container with a read-only model mount, restrictive security settings, Docker network mode `none` and no published ports. An approved start opens a random host-loopback proxy and tunnels each connection through the image's fixed stdio helper.
5. The Core waits for a bounded health/readiness check before marking the model available.
6. Chat requests go from UI to Core to the selected inference service. The Core owns conversation persistence, permission checks, streaming and cancellation.
7. On stop, the Core prevents new generations, handles or cancels active work, stops the container, releases leases and records the result.

### Document import and retrieval

1. The user imports a file into a workspace through the Core.
2. The Core verifies workspace permissions, validates the file and streams it to the memory service over the private network using a scoped ingestion operation.
3. The Core brokers the workspace data key to the memory service through a protected, short-lived channel. The memory service encrypts the original and derived data into its dedicated volume; plaintext and keys are not written to ordinary temporary files or logs.
4. The memory service returns document IDs, indexing status and bounded metadata. The Core persists ownership, workspace scope, digest and audit events.
5. On a chat retrieval request, the Core authorizes the workspace and document scope before asking memory to search.
6. The Core validates returned source IDs against its own metadata and only then includes permitted excerpts in the inference request.
7. The inference container never receives a vault mount or a direct memory-service address.

## Encryption and key management

- Use authenticated encryption (AEAD) for imported originals and sensitive derived content. Select and document a maintained Rust cryptographic implementation before writing the encryption module.
- Use envelope encryption: a random data-encryption key per file or bounded data object, wrapped by a master key held through an OS-backed secret store where available.
- Prefer Windows DPAPI, macOS Keychain and a supported Linux secret-service/keyring integration. Do not silently fall back to plaintext key files. If secure key storage is unavailable, require an explicit setup decision and clearly communicate the reduced protection.
- Keep key material out of SQLite settings, container images, Docker environment variables, command lines, logs, crash reports and source control.
- The Core brokers workspace-scoped data keys to the memory service only after checking the caller's permissions. The memory service decrypts only while processing an authorized request and keeps plaintext/keys in process memory; it must not persist decrypted copies in ordinary temporary directories. The inference container receives only the authorized excerpts needed for a specific generation, never a workspace key or full vault mount.
- Encrypt derived chunks, metadata containing sensitive content, embeddings and vector indexes, not only the original file. If the selected vector engine cannot encrypt its index natively, wrap its persistence layer or use an encrypted volume whose key is brokered by the Core; do not silently store plaintext indexes.
- Rotate keys by rewrapping data keys where possible. Record key version identifiers, never key material.
- Be explicit about the limit: once plaintext is supplied to a running memory or inference process, that process can access it while processing. Encryption at rest does not protect data from a compromised service or host administrator.

## Permissions and approvals

Permissions are evaluated by the Core, never by a container. Model output is untrusted and cannot grant itself access.

Suggested capability set (to be refined against the existing permission manifest):

- `models.read`, `models.import`, `models.delete`, `inference.execute`;
- `workspaces.read`, `documents.import`, `documents.read`, `documents.delete`, `memory.index`, `memory.search`;
- `containers.manage` reserved for Core/operator lifecycle operations.

Every request carries a Core-derived principal, workspace scope, operation ID and bounded request budget. A container does not receive a reusable operator token or master key. Destructive operations, permission changes and container profile changes require explicit operator approval. Routine chat and retrieval use already-granted narrow capabilities and do not trigger generic Docker-management approvals on every token.

The Core must verify returned document IDs and workspace ownership itself; it must not trust a memory container's claim that a result is authorized.

## Locks, transactions and concurrency

Different locks protect different resources:

- **SQLite transactions:** atomic updates to catalogue, conversations, workspace metadata, document records and job state.
- **Cross-process filesystem locks:** serialize model imports/deletes, encrypted-file writes, key rotation and vault cleanup across multiple Core processes.
- **Per-model lifecycle locks:** prevent simultaneous start/stop/replacement of the same model instance.
- **Per-workspace ingestion/index locks:** prevent duplicate or conflicting imports, re-indexes and deletes.
- **Generation registry and cancellation tokens:** track active streams and prevent stop/delete while a model is serving requests.
- **Resource leases:** account for CPU, RAM, disk, process count and GPU memory; release only after container state is reconciled.

Lock acquisition must have deadlines, stable ordering for operations needing multiple locks, and crash recovery. Never hold a SQLite transaction open while waiting on Docker or a long-running container operation. Persist operation intent/state before external side effects, then reconcile actual Docker state after restart.

## Container hardening

Use a typed profile per service type, not a generic container creation API.

Baseline controls, subject to engine compatibility:

- non-root UID/GID and read-only root filesystem;
- drop all Linux capabilities unless a documented capability is strictly required;
- no-new-privileges;
- no privileged mode, host PID/network/IPC, Docker socket mount or host device access by default;
- explicit CPU, memory, PID and storage limits; GPU device access is opt-in and narrowly scoped;
- only required read-only model mount or dedicated memory data volume;
- Docker network mode `none`, with no container network interface or published port; the inference server listens on container loopback and Core reaches it through a fixed `docker exec` stdio helper. A Core-owned TCP proxy binds only to an ephemeral `127.0.0.1` port on the host;
- bounded logs, health checks, startup/shutdown deadlines and container labels for ownership;
- image digest pinning, provenance and vulnerability review;
- container ownership verification before every lifecycle mutation.

Docker daemon access is highly privileged. Only the Core should access it. A compromised Docker daemon, host root or local administrator can bypass container isolation; this is outside the protection boundary of application-level permissions.

## Recovery and failure handling

- Persist container identity, image digest, profile version, selected model/workspace, resource lease intent and operation state.
- On startup, inspect only containers carrying the application's ownership labels; never adopt or mutate unrelated containers.
- Reconcile stale records and leases against actual runtime state.
- If the Core crashes during import, remove incomplete staging files and resume only from verified state.
- If a service crashes during ingestion or generation, mark the operation interrupted, preserve source data, and allow safe retry with idempotency keys.
- Do not delete model files or workspace data while a dependent container or job may still be using them.

## Delivery sequence

1. Define and test the data/key boundary and permission vocabulary.
2. Harden and integrate the existing Docker controller with ownership labels, approvals, locks, resource leases and crash recovery.
3. Add a typed inference container profile and Core-to-inference protocol adapter; prove one GGUF model can be started, queried and stopped.
4. Add a separate memory container, dedicated volume and workspace-scoped ingestion/search protocol.
5. Add encrypted document storage and Core-mediated plaintext brokering; verify no plaintext is left in ordinary temporary storage.
6. Implement chat orchestration with optional retrieval, source validation, streaming, cancellation and audit.
7. Build the UI against the Core API and add model/workspace management.

Do not start a full RAG feature before the encrypted data path and workspace authorization boundary are implemented. Do not expose generic Docker control to models, tools or the UI.
