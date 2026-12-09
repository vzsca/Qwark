# Qwark Beta — Quickstart

> This guide describes the current early-preview workflow. It is not a claim that every planned Qwark feature is available.

## Requirements

- Windows 10/11 x86-64 or a supported x86-64 Linux distribution.
- A local account with permission to run Qwark and write to its application-data directory.
- Docker Engine 28.3.3 or newer for the current isolated inference-container transport.
- Sufficient free disk space for the application and any GGUF models you import.

The current release packages are command-line launchers for a local web workspace. They are not native desktop installers.

## Download and verify

1. Download the archive matching your operating system from the GitHub Release.
2. Download `SHA256SUMS.txt`.
3. Verify the archive checksum before extracting it.

On Linux:

```sh
sha256sum --check SHA256SUMS.txt
tar -xzf qwark-*-linux-x86_64.tar.gz
cd qwark
./qwark
```

On Windows, verify the SHA-256 value with:

```powershell
Get-FileHash .\qwark-*-windows-x86_64.zip -Algorithm SHA256
```

Compare the displayed hash with the matching line in `SHA256SUMS.txt`, extract the ZIP, then run `qwark.exe`.

## Start the local workspace

Run `qwark` from the extracted directory. The Core listens on `http://127.0.0.1:4317` by default. On the first launch, it prints a one-time setup token in the terminal; enter that token on the sign-in page. Do not share the token.

1. Keep the Core process running while using Qwark.
2. Open [http://127.0.0.1:4317](http://127.0.0.1:4317) in your browser.
3. On first launch, copy the one-time setup token from the Core terminal into the sign-in page, then create the local owner account with a username, display name and password (minimum 12 characters).
4. On later launches, sign in with the same username and password.
5. Use the workspace to inspect the available local features.

The account is local to this installation; no email or cloud identity is involved. Sessions are stored in SQLite, expire after 30 days and survive a Core restart. The browser session cookie is HttpOnly and SameSite=Strict. Use the in-app sign-out control to revoke the current session. There is currently no password-reset flow; keep the owner credentials safe.

The API is bound to loopback. Do not expose it through a LAN address, reverse proxy, public tunnel or port-forward.

## Inference availability

The repository contains a candidate CPU inference image recipe and a workflow for publishing it to GHCR, but it does not yet provide a published, release-validated image digest. The example runtime configuration therefore leaves inference disabled. See the [inference image contract](inference-image-contract.md) and the [CPU image README](../images/llama-cpp/README.md) for the validation scope and current status.

When a maintained image has been published and validated, inference is enabled through the trusted Core runtime configuration file, `qwark-runtime.json` (by default in the current working directory). Set its `inference_image` field to the exact immutable reference emitted by the image publication workflow's run summary:

```json
{
  "inference_image": "ghcr.io/vzsca/qwark/qwark-llama-cpp-cpu@sha256:REPLACE_WITH_64_HEX_DIGEST"
}
```

Replace the example suffix with the complete 64-character SHA-256 digest. The placeholder above is illustrative and is not a usable image reference. Mutable tags such as `:latest` are rejected. The config file is trusted operator configuration; do not let an untrusted component or browser request choose the image. Set `QWARK_RUNTIME_CONFIG` to an absolute path if the file is stored elsewhere.

The managed inference image must implement the Qwark image contract:

- listens on `127.0.0.1:8080` inside the container;
- serves `GET /health` only when the model is ready;
- implements the OpenAI-compatible streaming endpoint `POST /v1/chat/completions`;
- loads the single read-only model file at the path supplied in `QWARK_MODEL_PATH`;
- includes the fixed `/qwark-stdio-proxy` helper required by Qwark's isolated transport.

Qwark runs the inference container without an external network interface or published ports and reaches it through a Core-owned host proxy bound to loopback. Do not weaken these restrictions to accommodate an image.

Do not use an arbitrary third-party image as a substitute. Until Qwark publishes and validates a reference image and its digest, model import/catalogue functionality must not be interpreted as a guarantee that inference can be started.

## Current limitations

This preview does not claim to provide:

- document ingestion, RAG or semantic memory;
- a plugin marketplace or a complete plugin manager;
- multi-user accounts, account recovery and account administration;
- a maintained, preconfigured inference image;
- full end-to-end validation of inference-container recovery after an unexpected Core restart on every supported Docker host; the Core persists create intents and reconciles uniquely labelled containers at startup, but this path still needs real-host release validation;
- production-grade backup, migration or upgrade tooling.

Check the release notes and the repository's public-beta readiness document before reporting a bug.

## Report a problem

Use the repository's Bug report issue template. Include the Qwark version, operating system, steps to reproduce and relevant sanitized logs. Never include passwords, session cookies, CSRF tokens, model files, private prompts or other secrets.
