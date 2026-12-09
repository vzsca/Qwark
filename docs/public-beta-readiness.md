# Public Beta Release Readiness

This checklist defines the release gates for the first public GitHub prerelease. A GitHub Actions build succeeding is necessary but does not, by itself, mean Qwark is ready for public testing.

## Release identity

- [ ] Select and document the exact scope of the beta.
- [ ] Merge the reviewed product changes into `main`.
- [ ] Confirm the release commit is the intended commit on `main`.
- [ ] Commit a complete `Cargo.lock` and use `cargo build --locked` in release builds.
- [ ] Update the changelog and known-limitations section.
- [ ] Create a version tag such as `v0.1.0-beta.1`.

## Product acceptance

- [ ] Fresh install works on a clean Windows x86-64 machine.
- [ ] Fresh install works on a clean Linux x86-64 machine.
- [ ] The Core starts and the local web UI loads at the documented address.
- [ ] First-run account registration, login rate limiting, cookie sessions, CSRF protection, session expiry and logout are tested end to end.
- [ ] GGUF import, validation, catalogue listing and removal work on both supported platforms.
- [ ] Conversation creation, streaming, cancellation, history and deletion work end to end.
- [ ] Application data survives a normal Core restart.
- [ ] Errors are actionable when Docker/Podman is absent, unavailable or too old.
- [ ] Create, list, verify and restore a backup from the Settings UI and CLI.
- [ ] Confirm backup contents include the account database, managed models and logs, and document excluded configuration.
- [ ] Export a backup to an encrypted portable package, import it into a clean data directory and verify the restored contents.
- [ ] Reject a wrong passphrase, truncated or modified encrypted package, unsafe manifest paths, oversized archives and hash mismatches without registering partial backups.
- [ ] Confirm temporary plaintext staging is removed after both successful and failed encrypted imports.
- [ ] Confirm the CLI passphrase workflow does not expose the passphrase in process arguments, terminal echo or logs.

## Inference acceptance — release blocker for a chat-capable beta

The required image behavior and security contract is documented in [Inference Image Contract](inference-image-contract.md).

- [ ] Publish a maintained reference inference image.
- [ ] Pin the image by its real immutable SHA-256 digest.
- [ ] Verify the image contract: `QWARK_MODEL_PATH`, `/health`, and streaming `/v1/chat/completions`.
- [ ] Test model start, readiness, generation, cancellation, stop and removal with a real Docker Engine.
- [ ] Test the supported Docker Desktop configuration on Windows.
- [ ] Verify resource limits and loopback-only exposure.
- [ ] Verify container cleanup and document the remaining recovery behavior.

If these checks are not complete, the release must be described as a UI/Core preview with inference unavailable or experimental. Do not advertise a complete local-chat experience.

## Security and reliability

- [ ] Run the dependency audit against the exact release commit.
- [ ] Run formatting, Clippy, tests and CLI smoke tests without regenerating the lockfile during the release build.
- [ ] Review the release diff and third-party dependency licences.
- [ ] Confirm no placeholder digests, credentials, local paths or test-only configuration are shipped.
- [ ] Verify the application never binds the API beyond loopback.
- [ ] Test malformed uploads, invalid GGUF files, insufficient disk space and interrupted uploads.
- [ ] Test clean shutdown and document what happens after an unexpected process or host restart.

## GitHub distribution

- [ ] Build and inspect the Windows and Linux archives.
- [ ] Verify the binaries start on clean machines without a Rust toolchain.
- [ ] Generate and independently verify `SHA256SUMS.txt`.
- [ ] Review the draft release notes and attached assets.
- [ ] Publish as a GitHub Pre-release only after all applicable gates pass.
- [ ] Monitor bug reports and publish a follow-up beta when critical issues are fixed.

## Current known blockers

- No maintained reference inference image is published.
- The current inference image contract has not been validated end to end against a published image.
- Managed container ownership, model associations and resource reservations are persisted and reconciled against Docker at Core startup. Existing reservations are restored even if current host capacity has fallen; this blocks new allocations until capacity is available. If Docker is temporarily unavailable at Core startup, Qwark keeps the durable records and reservations and still starts the UI. A running inference endpoint is deliberately not reused after restart; it must be re-verified through an approved start operation before chat can use it.
- The Core persists an approval-bound create intent before dispatch and atomically replaces it with the managed-container record. Startup reconciliation can recover a uniquely labelled container after a Core interruption and retains unresolved intents when Docker is unavailable or the result is ambiguous. A Docker-backed CI test now exercises an abrupt Core child-process exit after container creation and verifies recovery from the same SQLite database. Windows Docker Desktop validation remains a separate release gate.
- The committed lockfile is now validated with `cargo metadata --locked`; release packaging still needs to build with `--locked` on the exact tag.
- RAG/document memory, multi-user account management, account recovery and plugin management are outside the first beta scope.
