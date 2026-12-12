# Noscape Launcher integration

**Status:** proposed future integration; no Noscape client or bot-control implementation is included yet.

## Purpose

Qwark may optionally connect to Noscape Launcher as a management client for bots. Noscape remains the sole authority for bot lifecycle and bot configuration. Qwark supplies the assistant interface, intent handling and approval flow; it must not become a competing process manager.

This integration is optional. Qwark must remain fully usable when Noscape is not installed or is offline.

## Supported future capabilities

Subject to the scopes and capabilities advertised by the connected Noscape version, Qwark may expose a dedicated Skill/Tool for:

- Listing managed bots and reading lifecycle state.
- Starting, stopping and restarting a bot.
- Invoking administrator-registered commands with typed arguments.
- Rotating a Discord token through a write-only operation.
- Adding/removing Discord owners with explicit approval.
- Reading normalized health and resource statistics.
- Reading or following bounded, redacted logs.

Unsupported capabilities must be hidden or reported as unavailable. Do not infer support from a bot's name or runtime type.

## Connection architecture

Use a dedicated Noscape integration provider behind Qwark's existing Skill/Tool boundary:

1. An administrator explicitly pairs Qwark with a local Noscape instance.
2. Qwark stores only the revocable client credential required by the integration, protected using Qwark's existing secret-storage mechanisms.
3. A narrow bridge calls the versioned Noscape API and validates response schemas.
4. Qwark Core mediates tool permissions, per-operation approval, audit context and result presentation.
5. Noscape independently authenticates and authorizes every request.

The first supported connection should be local-only. Do not expose Noscape's API to the public internet, add a generic HTTP proxy, mount the Docker socket into Qwark, or grant Qwark direct access to Noscape's process/data directories. Remote access requires a separate security design.

## Permission and approval rules

Use distinct read and mutation permissions. Read-only access must not imply lifecycle or configuration authority.

High-impact operations require explicit approval for each operation:
- Invoking a registered command.
- Rotating a Discord token.
- Adding or removing an owner.
- Any future destructive or data-removal action.

The user-facing tool must describe the target bot and requested change before approval. Approval in Qwark does not replace authorization in Noscape. If either side denies an operation, fail closed.

Qwark must never request or display the plaintext Discord token. Token rotation is a write-only request; results may report success/failure and timestamp only. Do not place secret values in chat context, tool arguments retained in history, logs, traces or error messages.

## Legacy project compatibility

Legacy bot compatibility belongs primarily to Noscape's runtime adapters and import layer. Qwark should address bots by Noscape's stable bot ID and must not depend on executable paths, container IDs, project folder names or legacy config formats.

Noscape may expose both Windows native `.exe` processes and Dockerized bots through the same logical bot API. Qwark should use capability discovery and present runtime-specific information only when the server advertises it. It must not attempt to execute a bot executable itself.

## API contract expectations

- Versioned API (initially `/api/v1`) with explicit capability discovery.
- Stable bot IDs, typed request/response schemas and stable error codes.
- Operation IDs for asynchronous lifecycle changes.
- Pagination/cursors and strict size limits for logs.
- Timestamped metrics with explicit unavailable values and metric scope.
- Revocable pairing credentials and least-privilege scopes.
- Server-side authorization and audit records for every mutation.
- Secret redaction before any output reaches Qwark.

The Noscape-side contract is documented in the Noscape Launcher repository at `docs/integration/qwark-control-contract.md`.

## Implementation sequence

1. Finalize the Noscape API and bot descriptor contract.
2. Add a Qwark provider interface and capability discovery with mocked contract tests.
3. Implement secure local pairing and credential revocation.
4. Add read-only bot discovery, status, metrics and logs.
5. Add lifecycle actions with per-operation approvals.
6. Add registered commands, owner management and write-only token rotation.
7. Test compatibility against old Noscape API versions and legacy `.exe` projects.

## Security and reliability acceptance criteria

- Qwark cannot manage a bot unless it is paired and granted the required scope.
- Noscape remains functional when Qwark is offline.
- Qwark never receives plaintext Discord tokens.
- No arbitrary shell, PowerShell, CMD or Docker command execution is exposed.
- Owner and token mutations require explicit approval and Noscape authorization.
- Logs are treated as untrusted data, bounded and redacted.
- API disconnects, timeouts, revoked credentials and unsupported capabilities fail safely.
- Qwark does not claim an operation succeeded until Noscape confirms its result.
