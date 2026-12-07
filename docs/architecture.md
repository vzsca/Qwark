# Core architecture (initial contract)

This document records the current implementation boundary. The core discovers and validates component manifests and exposes a loopback-only read API. A Docker adapter, an explicit permission-grant model and a local component package manager are present. No component code is executed by the installer.

## Component model

A component manifest identifies a component independently from its implementation. The initial schema is `sic/v1` and is represented by `ComponentManifest` in `crates/sic-core/src/manifest.rs`.

- `model`: an inference model or model-serving endpoint.
- `tool`: an executable capability.
- `skill`: instructions/workflow metadata; it need not execute code.
- `plugin`: a package grouping one or more capabilities.

The manifest declares a runtime, requested permissions and optional component dependencies. A declaration is not a grant: permissions must be explicitly granted by the operator.

## Component package manager

`ComponentManager` installs a local package directory containing `component.yaml` into the configured component root. Installation validates the manifest, verifies that declared dependencies are already installed, copies files to a staging directory and renames the staging directory into place.

The initial installer rejects symbolic links and unsupported filesystem entries. It enforces limits of 2,048 files, 8,192 filesystem entries, 256 MiB total package size, a 1 MiB manifest and 32 directory levels. Unknown manifest fields are rejected, and the manifest ID must match its containing component directory. It does not download packages, execute install hooks, pull images or grant permissions. The CLI exposes `components list`, `components install`, `components uninstall` and `components order`. Uninstallation is refused while another installed component depends on the target.

`installation_order()` resolves the installed dependency graph and returns dependencies before dependents. Missing dependencies and cycles are errors.

## Discovery

At startup, the core scans immediate subdirectories of `./components` for `component.yaml` or `component.yml`. Invalid entries are reported and skipped. Component IDs must be unique.

## Permissions

`PermissionSet` represents the grants supplied to a protected operation and starts empty. A component manifest only declares requested permissions; loading or installing it does not change this set.

`PermissionStore` adds a persistent JSON-backed approval record. It stores requested permissions separately from approved grants, only allows approval of a permission actually requested by that component, supports revocation, and can reconstruct a component-scoped `PermissionSet`. Writes use a temporary file followed by an atomic rename. The store rejects symlinks, non-regular files, files larger than 1 MiB and, on Unix, files accessible by group or other users; newly created files use owner-only permissions. The store is a library-level foundation: it is not yet wired into startup, the CLI, the HTTP API or Docker runtime dispatch. Cross-process locking and a user-facing approval interface are not implemented.

## Audit log and action approvals

`AuditLog` writes structured JSON Lines records to a local append-only file. It validates event fields, rejects symlink/non-regular log paths, creates new files with owner-only permissions on Unix, syncs each appended record and refuses to exceed 64 MiB rather than silently rotating or truncating history. Audit summaries must remain short and non-sensitive: secrets, credentials and raw tool arguments must never be written to the log.

`ApprovalQueue` captures a component ID, required permission, human-readable summary and the exact JSON payload associated with a proposed action. Requests expire after at most 15 minutes, are never automatically approved, and cannot be consumed until explicitly approved. Denied requests cannot be consumed, and an approved payload can be retrieved exactly once. The queue writes request, approval, denial, expiry and consumption events to the audit log.

The approval queue is currently in-memory: pending requests are discarded when the core process exits. The `RuntimeController` now connects the persistent permission store, approval queue, audit log and container runtime adapter at the library boundary. It refuses to create approval requests without an existing `container_management` grant, requires a separate explicit one-time approval for every create/start/stop/remove operation, binds the ticket to the exact operation payload, and reloads the grant immediately before dispatch so revocation after approval blocks execution. It also records dispatch start and completion outcomes.

The controller is not yet wired to startup, CLI, HTTP API or an AI/tool dispatcher. Actor identities are caller-supplied and are not authenticated, so the controller must remain behind a trusted in-process boundary until API authentication and request-origin protections exist. The audit file is not tamper-proof, has no cross-process locking or rotation, and its path still requires trusted parent-directory ownership. An audit write failure after a runtime operation may leave the caller uncertain whether the operation completed; callers should inspect runtime state before retrying. These primitives are a stronger internal authorization boundary, not a complete application security boundary.

## Resource accounting

`ResourceManager` provides thread-safe, in-memory reservations against a capacity explicitly supplied by the caller. Its resource vector tracks CPU in millicores, memory bytes, storage bytes, process IDs and optional GPU-memory bytes. Reservations are atomic under a mutex, reject overcommit and can be released individually or by component. Snapshots expose configured capacity, reserved amounts, remaining amounts and active lease count.

The `RuntimeController` now reserves the resource vector attached to a container creation request before dispatching creation. If the runtime rejects creation, the reservation is released. Successful creation keeps a lease associated with the returned container ID; successful removal releases it. Reservations are intentionally conservative and remain held while a container is stopped, until it is removed. The Docker adapter applies the requested CPU, memory and PID limits to the container at creation time.

This is still not host telemetry. Capacity is supplied by the caller; the module does not detect physical RAM, CPU topology, free disk space, GPU devices or VRAM, inspect live workload usage, persist leases, or schedule priorities. Storage reservations are accounting-only because this adapter does not configure a Docker storage quota. The current Docker adapter rejects non-zero GPU-memory limits because it cannot enforce them. Leases and container-to-lease tracking are in memory and are lost on process restart; existing containers are not automatically reconciled. The same resource integration is not yet available for inference engines, VMs, Podman or native processes.


## Initial Docker adapter

The adapter uses the Docker CLI without invoking a shell. A runtime-neutral `ContainerRuntimeAdapter` contract defines listing, creation, start, stop and removal operations; Docker is the first implementation. It supports Docker Engine health detection, listing containers, creating containers with a fixed restrictive profile, and starting, stopping or removing containers by validated hexadecimal ID. Container creation and lifecycle operations require an explicit `container_management` grant. Removal is non-forced and does not request volume deletion.

Container creation currently requires an image already present locally and pinned by SHA-256 digest. It uses `--pull=never`, disables networking, makes the root filesystem read-only, drops all Linux capabilities, enables `no-new-privileges`, runs as UID/GID 65532, and applies fixed limits (1 CPU, 512 MiB memory, 128 PIDs and 1,024 open files). A restricted 64 MiB `/tmp` tmpfs is the only writable filesystem location. Container JSON logs are rotated at 10 MiB per file with at most three files. Host mounts, published ports, privileged mode and caller-selected network settings are not configurable.

Docker CLI calls have a 30-second timeout and stdout/stderr are read with a 64 KiB per-stream limit. The adapter exposes lifecycle operations through a runtime-neutral trait, but no HTTP endpoint or CLI command invokes them yet. The adapter does not yet provide a complete sandbox or a defense against a compromised Docker daemon or host kernel. Runtime operations are not exposed through HTTP, and the persistent permission store exists as a library module, but there is no user-facing approval workflow or protected API integration yet.

## Local API

The server binds to `127.0.0.1:4317` only.

- `GET /health`: service health.
- `GET /v1/components`: discovered and validated component manifests.

Lifecycle and installation methods are deliberately not exposed through HTTP yet. The local API remains read-only until authentication, request-origin protection, confirmation flows and audit logging are designed.
