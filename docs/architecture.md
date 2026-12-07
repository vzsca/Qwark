# Core architecture (initial contract)

This document records the current implementation boundary. The core discovers and validates component manifests and exposes a loopback-only read API. A first Docker adapter and an explicit permission-grant model are now present, but no lifecycle operation is exposed over HTTP.

## Component model

A component manifest identifies a component independently from its implementation. The initial schema is `sic/v1` and is represented by `ComponentManifest` in `crates/sic-core/src/manifest.rs`.

- `model`: an inference model or model-serving endpoint.
- `tool`: an executable capability.
- `skill`: instructions/workflow metadata; it need not execute code.
- `plugin`: a package grouping one or more capabilities.

The manifest declares a runtime and requested permissions. A declaration is not a grant: permissions must be explicitly granted by the operator.

## Discovery

At startup, the core scans immediate subdirectories of `./components` for `component.yaml` or `component.yml`. Invalid entries are skipped and logged. Component IDs must be unique.

## Permissions

`PermissionSet` represents operator grants and starts empty. A component manifest only declares requested permissions; loading it does not grant anything. Protected operations must check the grant set before running.

## Initial Docker adapter

The first adapter uses the Docker CLI without invoking a shell. It supports:

- Docker Engine health detection;
- listing containers and their current state;
- starting or stopping a container by validated hexadecimal container ID.

Start and stop require an explicit `container_management` grant. The adapter does not accept arbitrary Docker arguments or shell fragments.

This is an initial integration, not a complete container sandbox. Access to the Docker daemon is highly privileged. A later hardening pass must define safe container-creation defaults, resource limits, mounts, capabilities, network policy and image provenance.

## Local API

The server binds to `127.0.0.1:4317` only.

- `GET /health`: service health.
- `GET /v1/components`: discovered and validated component manifests.

Lifecycle methods are deliberately not exposed through HTTP yet. The local API remains read-only until authentication, request-origin protection, confirmation flows and audit logging are designed.
