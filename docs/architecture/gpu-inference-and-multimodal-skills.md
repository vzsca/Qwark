# GPU inference and multimodal skill architecture

## Status

Proposed architecture for the next inference milestone. This document records intended boundaries; it does not claim GPU passthrough or multimodal inference is implemented.

## Goals

- Preserve the Core-owned, networkless inference transport.
- Make GPU support explicit, measurable and fail-closed.
- Separate host telemetry, admission-control reservations and runtime enforcement.
- Represent optional multimodal support as an installed and approved Skill/Tool capability.
- Keep model and skill artifacts immutable, catalogued, hash-verified and read-only inside inference workloads.
- Never grant a skill arbitrary host paths, Docker arguments, shell commands or container privileges.

## 1. GPU resource model

### Host telemetry is not enforcement

The host resource collector should report GPU devices independently from the resource reservation manager. A device record should identify, where available:

- stable device/vendor identity and display name;
- backend/API support, for example CUDA, HIP/ROCm or Vulkan;
- total and currently available VRAM, with a timestamp and an explicit indication when telemetry is unavailable;
- driver/runtime information needed to decide whether a matching inference image can run.

Unknown telemetry must remain unknown. Qwark must not infer that a GPU is present, or that its memory is free, from a configured capacity.

ResourceManager reservations are admission-control accounting. They are not a VRAM quota: Docker CPU/RAM cgroups do not enforce a per-container GPU-memory ceiling. Qwark should reserve an estimated GPU-memory budget against a selected device, re-check live availability before start, and retain a configurable safety margin. Runtime-level device isolation and memory accounting must be reported separately from this estimate.

### Explicit device selection

A workload must request a named/identified GPU access profile. The adapter resolves that request to a supported runtime mechanism and a specific device. It must not silently use --gpus all, expose every host device, or accept arbitrary device paths from a component, skill, model or chat.

The runtime capability contract should distinguish at least:

- GPU device discovery;
- GPU device assignment/passthrough;
- GPU telemetry availability;
- whether the selected backend is usable by the pinned image.

A runtime that cannot prove it can enforce the requested device assignment must reject the workload. CPU inference remains the fallback only when the user or policy explicitly permits it.

### Backend and image strategy

Keep the existing CPU reference image as the portable baseline. Add separately versioned GPU image variants only after their build and runtime contracts are tested. Initial backend targets should be selected from actual supported host/runtime combinations; CUDA, HIP/ROCm and Vulkan are distinct integration paths, not interchangeable flags.

The image digest, backend identity, llama.cpp source revision and build options must be recorded together. A model must never cause the image to download executable code or select a mutable image tag at runtime.

## 2. Multimodal projector as a model extension exposed through Skill/Tool

### Important distinction

An mmproj file is an auxiliary model artifact consumed by the inference engine. It is not a standalone model, an executable skill, or an independently selectable inference target. It extends a compatible base model with a capability such as image understanding.

Qwark should therefore represent it as a **model extension** attached to the base model. The extension's metadata and lifecycle can be installed, enabled and exposed through the existing Skill/Tool system, but the extension must retain an explicit parent-model relationship. A Skill/Tool is the user-facing capability and authorization boundary; the mmproj remains a typed data artifact belonging to that model extension.

### Skill declaration and compatibility

A model-extension descriptor, validated by Core and optionally surfaced by a Skill/Tool, should declare:

- extension identifier and capability identifier, initially vision.image-input;
- exactly one compatible base-model ID (or a tightly validated compatibility family where explicitly supported);
- projector artifact identifier, format, exact size and SHA-256;
- extension version and compatibility constraints;
- provenance and declared licence metadata;
- compatible inference engine/backend requirements;
- optional, bounded processing settings supported by the engine.

The extension descriptor must not declare arbitrary host paths, shell commands, Docker flags, environment variables, network endpoints or writable mount targets.

The Core verifies the artifact hash and format, confirms that the extension is installed and enabled for the selected base model and conversation/workload, and checks compatibility with the selected inference image before creating the container. A mismatched parent model, missing extension or unsupported backend fails closed with an actionable diagnostic.

### Artifact placement and runtime binding

Keep the primary language model in the existing model catalogue at /model.gguf. Store the projector as a separately hashed artifact **within the base model's extension set**, not as another model record. When the extension is enabled, Core resolves its internal artifact ID and mounts only that file read-only at a fixed, Core-defined location such as:

    /qwark/extensions/<validated-extension-id>/mmproj.gguf

The path is derived by Core from a validated extension ID; it is never accepted from UI input or model-generated output. The inference adapter constructs the supported llama.cpp argument --mmproj from this trusted binding. Skills cannot inject arbitrary inference arguments.

If no compatible vision extension is enabled for the selected base model, the projector is not mounted and image input is rejected or clearly reported as unsupported. The Skill/Tool does not receive general filesystem access. Image bytes supplied to a conversation are handled as bounded request data and are not persisted by the extension unless a separate, explicit storage feature is designed.

### User-facing tool behavior

The installed Skill/Tool exposes a capability such as image understanding to the chat orchestrator. It can report whether a compatible extension is installed and ready for the selected model. The inference engine performs the actual image encoding; Qwark's extension layer handles model association and artifact integrity, while the Skill/Tool layer handles discovery, user approval and policy.

This is preferable to treating mmproj as a second independent language model, an unrelated skill payload, or an arbitrary generic volume.

## 3. Workload and security changes

The future workload contract should express:

- one required primary model artifact;
- zero or more explicitly enabled model extensions, each with a typed role and a required parent-model association;
- read-only mounts only, at Core-defined targets;
- requested GPU identity and estimated VRAM budget;
- backend/image compatibility requirements.

Validation must reject duplicate roles, duplicate IDs, unsafe identifiers, path traversal, writable mounts, undeclared artifacts and unsupported combinations. The Docker adapter should build final create arguments from typed fields only.

The existing isolation requirements remain mandatory:

- --network=none, no published ports and no host networking;
- read-only root filesystem, dropped capabilities and no-new-privileges;
- non-root UID/GID and bounded CPU, RAM, PIDs, temporary storage and logs;
- fixed stdio helper and Core-owned loopback proxy;
- no Docker socket, shell entrypoint override or skill-controlled command;
- immutable image digest and read-only, hash-verified artifacts.

GPU device assignment is an explicit exception to the current no-device-passthrough baseline, not a reason to weaken unrelated isolation controls. Device nodes and runtime hooks must be narrowly scoped and inspected after container creation.

## 4. Delivery sequence

1. Hardware inventory: define typed GPU/device snapshots and platform-specific collectors; preserve unknown values when unavailable.
2. Runtime capability contract: add explicit GPU discovery/assignment capabilities and fail-closed adapter behavior.
3. Admission control: connect per-device VRAM estimates and reservations to inference start/stop/recovery; document that reservations are not hard quotas.
4. GPU image variants: build and test backend-specific immutable images, beginning with one supported host/runtime combination.
5. Model extension catalogue: add typed, hash-verified auxiliary artifacts attached to a parent model, with extension ownership and cleanup rules.
6. Vision capability: expose the model's installed vision extension through the Skill/Tool system, with compatibility checks and trusted --mmproj binding.
7. Acceptance tests: exercise unsupported GPU, unavailable telemetry, wrong device, insufficient VRAM, hash mismatch, incompatible model, missing skill, image request without vision capability, start/stop/restart and Windows Docker Desktop.

Do not advertise GPU or multimodal support as available until the corresponding runtime/image and real-model acceptance tests pass.

## 5. llama.cpp interface reference

The current llama.cpp multimodal interface loads a primary model with -m and an associated projector with --mmproj; the projector can be offloaded separately to a supported GPU device. This confirms that the projector is an auxiliary artifact used alongside the base model. In Qwark it should be a model extension; the Skill/Tool layer exposes and authorizes the resulting capability.

References:
- https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md
- https://github.com/ggml-org/llama.cpp/blob/master/tools/mtmd/README.md
- https://github.com/ggml-org/llama.cpp/blob/master/docs/build.md
