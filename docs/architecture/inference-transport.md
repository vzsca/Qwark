# Core-to-Inference transport

## Decision

The Core must not connect to a container IP address directly. Docker Desktop uses a VM boundary on Windows and macOS, so container addresses are not a portable host-side API. The Core instead uses a Docker-managed host-loopback publication and derives the assigned port from a verified post-start inspect result.

The intended transport is:

1. Core creates a dedicated, application-owned Docker bridge network with `--internal`.
2. Core verifies the network's driver, internal flag and ownership labels before attaching a workload.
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
- An internal bridge network is required to prevent the inference workload from receiving ordinary external network connectivity.
- The model directory remains a read-only bind mount.
- The Core does not infer a port from image metadata, logs or an unverified API response.

Docker documents that loopback-bound published ports are host-only, and that internal networks block traffic to and from other networks while still allowing host-to-container communication. Docker also documents a localhost-published-port exposure issue on Engine versions older than 28.0.0 for peers on the same layer-2 segment. The lifecycle implementation must therefore enforce Docker Engine 28.0.0 or newer before enabling this transport, rather than assuming loopback publication is equally safe on older daemons.

## Implementation boundary

`inference_transport::endpoint_from_inspect_json` implements the fail-closed post-start port-mapping validation and endpoint derivation. It is intentionally not wired into container creation or chat dispatch yet.

The remaining integration work is to add owned internal-network create/inspect/remove operations, pass the generated network name into the approved inference workload, configure the selected inference image to listen on `0.0.0.0:8080`, and make network/container cleanup recoverable after partial failures. A live Docker integration test is required before this transport is enabled by default.
