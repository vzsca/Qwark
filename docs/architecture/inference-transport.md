# Core-to-Inference transport

## Decision

The Core must not connect to a container IP address directly. Docker Desktop uses a VM boundary on Windows and macOS, so container addresses are not a portable host-side API. The Core instead uses a Docker-managed host-loopback publication and derives the assigned port from a verified post-start inspect result.

The intended transport is:

1. Core creates a dedicated, application-owned Docker bridge network with `--internal` and IPv4 gateway mode `nat`.
2. Core verifies the network's driver, internal flag, NAT gateway option and ownership labels before attaching a workload. The `--internal` flag blocks ordinary external-network connectivity; NAT gateway mode is required for Docker to establish the explicitly loopback-bound host-port publication.
3. The inference container publishes only its fixed internal TCP service port, `8080/tcp`, to an ephemeral host port explicitly bound to `127.0.0.1`.
4. The inference server listens on `0.0.0.0:8080` inside the container. This is necessary because the container's loopback interface is not the Docker bridge interface.
5. The Core starts the container only through the existing approval-controlled lifecycle path, then inspects it again.
6. Core accepts the endpoint only when both `HostConfig.PortBindings` and `NetworkSettings.Ports` contain exactly one mapping, `8080/tcp`, with `HostIp=127.0.0.1` and the same valid, non-zero ephemeral host port.
7. The existing HTTP backend connects to `http://127.0.0.1:<assigned-port>`. It rejects non-loopback endpoints, disables environment proxies and refuses redirects.

## Security properties

- No host networking.
- No wildcard host bind (`0.0.0.0` or `::`).
- No fixed host port; Docker allocates one to avoid collisions.
- No other published ports.
- No container IP address is trusted or exposed to the UI.
- An internal bridge network prevents ordinary external network connectivity.
- The internal network has a host-side bridge gateway in NAT mode. The inference workload may reach host services listening on that gateway address; the Core API and other privileged local endpoints must therefore remain bound to loopback and must not listen on the Docker bridge or wildcard interfaces.
- The Core reaches the inference service through the explicitly published host-loopback port. Docker's `isolated` gateway mode is not used because Docker disables the host-port NAT mapping in that mode, leaving `NetworkSettings.Ports` null even when `HostConfig.PortBindings` contains a requested mapping.
- Only the selected catalogue GGUF file is mounted read-only at `/model.gguf`; the image receives `QWARK_MODEL_PATH=/model.gguf` and does not receive the full model directory.
- The Core does not infer a port from image metadata, logs or an unverified API response.

Docker documents that loopback-bound published ports are host-only, and that internal networks block traffic to and from other networks while still allowing host-to-container communication. Docker also documents a localhost-published-port exposure issue on Engine versions older than 28.0.0 for peers on the same layer-2 segment. The lifecycle implementation must therefore enforce Docker Engine 28.3.3 or newer before enabling this transport, rather than assuming loopback publication is equally safe on older daemons.

## Implementation status

The Docker adapter now creates a per-approval internal bridge network in NAT gateway mode, verifies its effective configuration and ownership labels, attaches the stopped inference container, and reserves only `127.0.0.1::8080/tcp`. On approved start it requires Docker Engine 28.3.3 or newer, revalidates the network, starts the container, then derives the endpoint only after verifying the effective port mapping and exclusive network attachment. On approved removal it removes the container and then attempts to remove the now-unattached owned network.

`inference_transport::endpoint_from_inspect_json_for_network` is the fail-closed post-start validation path. The Docker adapter now returns the verified endpoint to the Core controller. The controller keeps it in an in-memory container-to-endpoint registry and maps the selected model to its managed container; it clears the endpoint after a successful stop or removal. This registry is not persisted across Core restarts. `ManagedLocalOpenAiBackend` resolves the selected model's active endpoint through the controller, reuses a loopback-only HTTP client, and forwards OpenAI-compatible SSE tokens through the authenticated conversation API. The API returns a request ID and supports explicit cancellation; dropping the SSE receiver also cancels the upstream request. After endpoint verification, the Core polls the server's `/health` endpoint for up to five minutes using a loopback-only HTTP client with proxies and redirects disabled and a strict overall deadline. A failed readiness probe causes the Core to stop the container and fail the start operation. The selected image must honor `QWARK_MODEL_PATH` (currently `/model.gguf`), load that single read-only GGUF file, listen on `0.0.0.0:8080`, and expose the expected OpenAI-compatible API. This image contract and the health endpoint behavior are not yet verified by a maintained reference image or an end-to-end Docker test.

A live Docker integration test is required to validate that internal NAT bridge publication behaves consistently on Linux, Docker Desktop for Windows, and Docker Desktop for macOS. The tradeoff is explicit: the container can reach host services exposed on the bridge gateway, so Core and administrative APIs must remain loopback-only. Cleanup after daemon crashes can still leave orphaned resources; startup reconciliation is not implemented.
