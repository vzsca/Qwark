# Local account authentication

## Product behavior

Qwark is a single-operator local application for this milestone.

- On first launch, Core exposes only the public shell, health endpoint and account bootstrap endpoints.
- The first visitor is shown the account creation screen.
- The owner creates the local account with a username, display name and password.
- Once the account exists, registration is permanently closed; subsequent visitors see the sign-in screen.
- The same username and password are used for every later sign-in.
- No email address, cloud identity provider, telemetry identity or external account is required.

## Security requirements

- Store the password using PBKDF2-HMAC-SHA256 with 600,000 iterations and a unique 128-bit random salt (using the already locked Ring cryptographic implementation). Never store or log plaintext passwords.
- Normalize and validate usernames; compare login identifiers without leaking whether the account exists.
- Rate-limit registration/login attempts and use generic invalid-credentials responses.
- Issue high-entropy opaque sessions. Store only token digests server-side.
- Persist session expiry and revocation state in SQLite so a Core restart does not silently invalidate a valid remembered session.
- Use an HttpOnly, SameSite=Strict cookie for the session. Derive a stable, domain-separated CSRF token from the random session secret and require it on every state-changing request.
- Restrict the Unix application data directory to mode 0700 and the SQLite database to mode 0600.
- Do not put bearer tokens or passwords in localStorage.
- Provide logout that revokes the current session. Multi-session revocation is not implemented yet.
- Keep the Core bound to loopback and retain Host/Origin validation.
- Account bootstrap must be atomic: concurrent first-run requests must never create two owners.
- Password reset and account recovery are not implemented; there is no email reset flow.

## API contract

- `GET /v1/auth/status`: public; returns whether initial setup is required.
- `POST /v1/auth/register`: public only while no account exists; accepts username, display name and password.
- `POST /v1/auth/login`: public; accepts username and password.
- `GET /v1/auth/me`: authenticated; returns the local identity and stable CSRF token.
- `POST /v1/auth/logout`: authenticated and CSRF-protected; revokes the current session.
- All other API routes remain protected.

## Acceptance tests

- Fresh database requires setup and exposes no protected API operations.
- First valid registration creates exactly one account.
- A second registration is rejected, including concurrent attempts.
- Correct credentials create a session; incorrect credentials do not.
- Password hashes differ for equal passwords due to unique salts.
- Concurrent failed logins cannot exceed the five-attempt process-local limit.
- Repeated session bootstrap in multiple tabs returns a stable CSRF token.
- Sessions survive Core restart until expiry/revocation.
- Logout invalidates the session.
- Missing/invalid CSRF is rejected for every state-changing API operation.
- Login rate limiting is enforced.
- UI shows sign-up only before setup and sign-in afterwards.

## Member accounts

The first account is the **owner**. The owner can create **member** accounts
(`POST /v1/users`), disable, delete, or reset the password of a member, and
members can change their own password (`POST /v1/auth/password`).

- Sessions record their user. Disabling, deleting or resetting a member revokes
  their sessions immediately; the API middleware also re-resolves the role on
  every request.
- Members may use chat, their own conversations and their own Library. Every
  administrative route (approvals, backups, runtimes, containers, model import,
  users, plugins, two-factor setup) returns `403` for members.
- Conversations and library documents belong to one user. A user asking for
  another user's conversation receives `404`, not `403`. Conversations created
  before member accounts existed belong to the owner. Deleting a member deletes
  their conversations and documents.
- Two-factor authentication is currently owner-only, because it encrypts the
  TOTP secret with the owner's password.
