# Core architecture (initial contract)

This document records the first implementation boundary. It is intentionally small: the core can discover and validate component manifests and expose a loopback-only read API. It does not execute plugins yet.

## Component model

A component manifest identifies a component independently from its implementation. The initial schema is `sic/v1` and is represented by `ComponentManifest` in `crates/sic-core/src/manifest.rs`.

- `model`: an inference model or model-serving endpoint.
- `tool`: an executable capability.
- `skill`: instructions/workflow metadata; it need not execute code.
- `plugin`: a package grouping one or more capabilities.

The manifest declares a runtime and requested permissions. A declaration is not a grant: permissions must be checked by the core before any future execution path is implemented.

## Discovery

At startup, the core scans immediate subdirectories of `./components` for `component.yaml` or `component.yml`. Invalid entries are skipped and logged. Component IDs must be unique.

## Runtime boundary

`RuntimeAdapter` is the abstraction boundary for Docker, Podman, native processes, virtual machines and remote services. The first commit defines the shared health contract only. No runtime can launch commands or containers in this version.

The next runtime milestone should implement Docker health detection first, then lifecycle methods with explicit permission evaluation, resource limits, cancellation and audit events. Native process execution must not be enabled by default.

## Local API

The server binds to `127.0.0.1:4317` only.

- `GET /health`: service health.
- `GET /v1/components`: discovered and validated component manifests.

This API is read-only. Authentication, mutation routes and remote binding must not be added until an explicit security design exists.


## Permissions

`PermissionSet` represents operator grants and starts empty. A component manifest only declares requested permissions; loading it does not grant anything. The core must obtain an explicit grant before allowing a protected operation.

## Initial Docker adapter

The first adapter uses the Docker CLI without invoking a shell. It supports engine health detection, container listing, and start/stop by validated hexadecimal container ID. Start and stop require an explicit `container_management` grant.

Lifecycle methods are deliberately not exposed through HTTP yet. The local API remains read-only until authentication, request-origin protection, confirmation flows and audit logging are designed. The adapter is an initial integration, not a complete container sandbox: Docker daemon access is highly privileged, so a later hardening pass must define safe container creation defaults, resource limits, mounts, capabilities, network policy and image provenance.
