# Qwark Inference Image Contract

This document defines the OCI image contract required by Qwark's managed inference runtime. An image is not supported merely because it exposes an OpenAI-compatible API: it must satisfy every requirement below and pass the real Docker integration suite before being recommended to users.

## Image and process

- Publish an OCI image for each supported host architecture.
- Reference the image by an immutable `@sha256:` digest in the trusted Core runtime configuration.
- The image must already exist in the local container runtime before Qwark creates an inference container. Qwark currently invokes Docker with `--pull=never`.
- Provide a fixed image entrypoint. Qwark does not accept a caller-controlled command for inference workloads.
- Run successfully as UID/GID `65532:65532`; do not require root.
- Do not require Linux capabilities, privileged mode, host networking, writable root filesystems, or access to the Docker socket.
- Do not depend on network access to download model files, executable code, or runtime dependencies after startup.

## Model input

Qwark mounts exactly one catalogued GGUF model at `/model.gguf` as a read-only bind mount and sets:

```text
QWARK_MODEL_PATH=/model.gguf
```

The image must load that file without modifying it. It must not expect a host path, arbitrary additional model directory, or writable model cache. Any temporary files must fit within the container's bounded `/tmp` tmpfs.

## Network and HTTP API

The inference process must:

- Listen on `127.0.0.1:8080` inside the container; it must not bind to a container interface or wildcard address.
- Serve `GET /health`; return a successful HTTP status only when the server is ready to accept inference requests.
- Implement `POST /v1/chat/completions` with OpenAI-compatible chat messages.
- Support server-sent-event streaming when the request contains `"stream": true`.
- Emit token content in `choices[0].delta.content` and terminate the stream with `data: [DONE]`.
- Return useful non-2xx errors for invalid requests and model-load failures.
- Avoid redirects for the health and chat endpoints.

The image must also include an executable `/qwark-stdio-proxy`. It connects only to `127.0.0.1:8080` inside the same container network namespace and forwards raw bytes between that TCP connection and its stdin/stdout. It must not invoke a shell, accept a caller-controlled command, or connect to any other address.

Qwark creates the inference container with `--network=none` and no published ports. Core binds a random host-side TCP proxy to `127.0.0.1`; each accepted connection is carried through a fixed `docker exec -i --user=65532:65532 <container> /qwark-stdio-proxy` process. The helper is part of the immutable image contract.

## Runtime constraints enforced by Qwark

The managed container is created with:

- read-only root filesystem;
- all Linux capabilities dropped;
- `no-new-privileges`;
- UID/GID `65532:65532`;
- bounded CPU, memory, swap and PID count;
- a small no-exec temporary filesystem;
- bounded JSON-file logs;
- no automatic restart policy;
- one read-only model-file mount;
- Docker network mode `none` (container loopback only; no external network interface);
- no published container ports;
- a Core-owned host proxy bound only to `127.0.0.1`, carried through the fixed stdio helper.

The image must remain functional under these restrictions. Do not weaken the Core's container policy to accommodate an image.

## Candidate CPU reference image

The repository includes a candidate CPU image recipe under `images/llama-cpp`. It builds `llama-server` from the full, verified upstream source commit `6e782a1e679bc9dcc1d9ea65b0f97baa97666008`, includes the fixed loopback stdio helper, and uses a fixed local model path. Docker CI builds the image and exercises it with `SmolLM2-135M-Instruct-Q4_K_M.gguf` from `unsloth/SmolLM2-135M-Instruct-GGUF`, pinned to revision `9e6855bc4be717fca1ef21360a1db4b29d5c559a` and checked against a committed SHA-256. The passing real-GGUF smoke test verifies model loading, non-streaming and streaming chat, and container restart/stop/removal. It does not measure response quality or performance, test cancellation under load, or validate other host/runtime combinations. The recipe remains a candidate until an immutable production image digest is published and the remaining release checks below are completed.

## CI fixture scope

The repository's `tests/inference-fixture` image is a minimal, non-production HTTP server used only to exercise Qwark's Docker security profile, read-only model mount, readiness polling, OpenAI-compatible response handling, restart and cleanup against a real Docker Engine, including the fixed `docker exec` stdio tunnel. It is not a model runner, does not parse or execute GGUF weights, and does not establish inference quality or performance. Passing the fixture suite is necessary integration coverage, but it does not replace validation of a maintained reference image with a real GGUF model.

## Required validation before publication

A candidate image is not release-ready until automated or recorded integration tests verify:

1. Image digest resolves and the image is present locally.
2. Container creation succeeds under the enforced security profile.
3. The process starts as UID/GID 65532 and loads the mounted GGUF without writing to it.
4. `GET /health` remains unsuccessful until model loading completes, then becomes successful.
5. A non-streaming and a streaming chat completion both return valid responses.
6. Streaming handles fragmented network chunks and terminates with `[DONE]`.
7. Cancellation, stop, removal and restart work.
8. The Core's random loopback proxy is reachable only from the host, while the container has no network interface or published port.
9. The same contract passes on every host/runtime combination Qwark claims to support, including Docker Desktop on Windows if Windows inference is advertised.

Until a maintained image has passed these checks and its immutable digest is published, Qwark must describe managed inference as unavailable or experimental. Never substitute an unreviewed third-party image or a mutable tag.
