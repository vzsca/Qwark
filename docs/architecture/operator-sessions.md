# Local operator sessions

## Purpose

The Core API is bound to loopback, but loopback binding alone is not an operator identity check. Before adding state-changing chat, model or runtime routes, the API requires a short-lived local operator session.

This is a local pairing mechanism, not a remote identity provider. It does not make the API safe to expose on a LAN or the public internet.

## Pairing flow

1. On Core startup, generate a cryptographically random, one-time pairing code.
2. Print the code to the foreground terminal once. Do not write it to structured logs, SQLite, or persistent files.
3. The local UI submits POST /v1/session with JSON { "pairing_code": "..." }.
4. The Core validates the code, consumes it, and returns a bearer token plus a CSRF token.
5. The UI keeps the credentials in process memory and sends the bearer token on subsequent API requests.
6. Restarting the Core invalidates all sessions and generates a new pairing code.

Pairing attempts are rate-limited to five failures per minute. A successful pairing consumes the code so it cannot be replayed to create another session.

## Session contract

### POST /v1/session

Unauthenticated pairing endpoint. It still passes the loopback Host/Origin checks and the global request concurrency and timeout limits.

Request:

    { "pairing_code": "one-time-code" }

Successful response (201 Created):

    {
      "token": "opaque-bearer-token",
      "csrf_token": "opaque-csrf-token",
      "expires_in_seconds": 43200
    }

The token is valid for 12 hours. The Core stores only SHA-256 digests of the bearer and CSRF tokens in memory.

### Authenticated requests

Send an Authorization: Bearer <token> header.

For every non-safe HTTP method, also send an X-QWARK-CSRF: <csrf_token> header.

Safe methods are GET, HEAD and OPTIONS. Missing, expired or invalid credentials receive 401 Unauthorized. A missing session authority fails closed.

### DELETE /v1/session

Requires a valid bearer token and CSRF token. Revokes the current session and returns 204 No Content.

### GET /health

Remains unauthenticated for local process supervision. It reveals only basic service status and no user or model data.

## Security properties and limitations

- The listener remains bound to 127.0.0.1; Host and Origin validation remains mandatory.
- The API rejects requests without an operator session, except health checks and the one-time pairing endpoint.
- Pairing secrets are never persisted. Session credentials are memory-only and expire after 12 hours.
- Pairing attempts are rate-limited. Session tokens are opaque random values; only their hashes are retained.
- Browser mutations require a per-session CSRF header in addition to the bearer token.
- The browser UI should keep credentials in memory, not local storage, and must clear them on logout or expiry.
- Do not enable permissive CORS. Do not expose this API through a reverse proxy, LAN bind or tunnel without a separate threat-model review.
- A compromised local process running as the same OS user remains outside this mechanism's protection boundary. OS account isolation and endpoint security remain necessary.
- The foreground-terminal pairing display is an initial developer workflow. A packaged desktop UI will need a deliberate, OS-protected pairing handoff before background startup is enabled.

## Implementation status

The Core has the in-memory pairing/session authority and API middleware. The current API surface remains read-only apart from session creation/revocation. Chat routes and other state-changing routes must be added only after the UI's credential handoff and CSRF behavior are integrated and tested end to end.
