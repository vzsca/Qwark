# Core-to-Inference transport

## Decision

Inference containers run with Docker network mode `none`. They have only their own loopback interface, no external network interface and no published host ports. The inference server listens on `127.0.0.1:8080` inside the container.

The Core communicates through a small, fixed stdio helper included in the immutable inference image. The helper connects to the server's container-local loopback socket and forwards bytes between that TCP connection and stdin/stdout. Core creates a random host-side TCP listener bound exclusively to `127.0.0.1`; each accepted connection starts a non-interactive Docker exec session:

```text
LocalOpenAiBackend
      |
      | HTTP to 127.0.0.1:<ephemeral>
      v
Core loopback TCP proxy
      |
      | docker exec -i --user=65532:65532 <container> /qwark-stdio-proxy
      v
Image stdio helper
      |
      | TCP to 127.0.0.1:8080 (container namespace)
      v
Inference HTTP server
```

The Core does not use a container IP, Docker bridge, host networking, published port or arbitrary shell command. The proxy listener and active exec sessions are owned by the Docker runtime adapter and are shut down when the container stops or is removed.

## Lifecycle

1. Core creates a stopped inference container with `--network=none`, no published ports, the fixed `qwark.transport=exec-stdio` label and the existing restrictive security profile.
2. Core inspects the created container and rejects it unless the network mode is exactly `none`, the Docker network attachment is only `none`, and `HostConfig.PortBindings` is absent, null or empty.
3. On an approved start, Core starts the container and binds a random TCP listener to `127.0.0.1`.
4. Each accepted local connection launches the fixed Docker exec helper as UID/GID `65532:65532`. The helper forwards bytes only to the inference server's container-local loopback port.
5. The Core polls `GET /health` through that same loopback tunnel. Only after readiness succeeds does the controller register the endpoint for chat.
6. The existing HTTP backend sends OpenAI-compatible chat requests through the proxy. It continues to enforce loopback-only URLs, disable environment proxies and refuse redirects.
7. On stop or removal, Core closes the host listener, signals active tunnel tasks to terminate their Docker exec processes, and then performs the approved container lifecycle operation.

## Security properties

- Docker network mode `none`: no external interface, route, bridge gateway or container egress.
- No Docker port publication and no dependency on Docker's internal-network port-mapping behavior.
- The inference server listens only on container loopback; the helper is the only supported path to it.
- The host-side proxy binds only to `127.0.0.1` on an ephemeral port.
- Docker exec uses a validated full container ID, the inspected local Docker endpoint, a fixed helper path and UID/GID `65532:65532`. It never invokes a shell or accepts a caller-controlled command.
- No Docker socket, host networking, wildcard bind, LAN-facing endpoint or container IP is exposed to the UI.
- The image receives only the selected GGUF file, mounted read-only at `/model.gguf`, and `QWARK_MODEL_PATH=/model.gguf`.
- The helper must not resolve DNS or connect to any address other than `127.0.0.1:8080` inside its own container namespace.

The local HTTP proxy is a host-local interface, not an authentication boundary between processes running under the same OS user. It is not returned to browser code or component-controlled input; the controller stores it only for the lifetime of the approved managed container.

## Legacy network cleanup

Older Qwark builds created per-approval internal Docker bridge networks and published a loopback port. The runtime retains strict, fail-closed cleanup for empty legacy networks left behind by interrupted operations. New inference containers do not create or attach to those networks. Cleanup still requires exact Qwark ownership/policy labels and an explicit empty attachment map; foreign, malformed, attached or uninspectable networks are left untouched.

## Implementation status

The Docker adapter now builds the networkless container profile and the Core-side exec-stdio proxy. The image contract requires the fixed `/qwark-stdio-proxy` helper and a loopback-only inference server. A real-Docker Linux CI fixture exercises container creation, effective security-profile inspection, readiness, streaming and non-streaming chat, restart, stop, proxy shutdown and removal.

The fixture is not a production model engine. A maintained immutable reference image, real GGUF loading, inference quality/performance, cancellation under load and Windows Docker Desktop behavior remain release gates. The controller does not persist proxy endpoints across Core restarts; an approved start creates a fresh listener and tunnel.
