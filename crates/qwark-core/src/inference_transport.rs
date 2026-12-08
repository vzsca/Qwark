use serde_json::Value;
use thiserror::Error;

/// Fixed TCP port used by the local inference service inside its container.
pub const INFERENCE_CONTAINER_PORT: u16 = 8080;
const INFERENCE_PORT_KEY: &str = "8080/tcp";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum InferenceTransportError {
    #[error("Docker inspect returned invalid JSON: {0}")]
    InvalidJson(String),
    #[error("Docker inspect must return exactly one container")]
    InvalidContainerCount,
    #[error("Docker inspect omitted or invalid {0}")]
    MissingField(&'static str),
    #[error("Inference container must not use host, none, or container network mode")]
    UnsafeNetworkMode,
    #[error("Inference container must have exactly one published TCP port: 8080")]
    UnexpectedPortBindings,
    #[error("Inference port must be bound exclusively to host loopback 127.0.0.1")]
    NonLoopbackBinding,
    #[error("Docker did not allocate a valid non-zero host port")]
    InvalidHostPort,
    #[error("Docker HostConfig and NetworkSettings port mappings do not match")]
    PortMappingMismatch,
    #[error("Inference container is not attached exclusively to its Core-owned network")]
    UnexpectedNetworkAttachment,
    #[error("Inference container is attached to an unexpected network")]
    WrongNetwork,
}

/// Resolve the host-loopback endpoint from a post-start Docker inspect result.
///
/// The container must publish only 8080/tcp, bound to 127.0.0.1 on an
/// ephemeral host port. Both HostConfig and NetworkSettings are checked so
/// the endpoint is not inferred from an unverified or stale mapping.
pub fn endpoint_from_inspect_json(output: &str) -> Result<String, InferenceTransportError> {
    endpoint_from_inspect_json_inner(output, None)
}

/// Resolve the endpoint only when the container uses exactly the expected
/// Core-owned network and no additional network attachments.
pub fn endpoint_from_inspect_json_for_network(
    output: &str,
    expected_network: &str,
) -> Result<String, InferenceTransportError> {
    endpoint_from_inspect_json_inner(output, Some(expected_network))
}

fn endpoint_from_inspect_json_inner(
    output: &str,
    expected_network: Option<&str>,
) -> Result<String, InferenceTransportError> {
    let documents: Vec<Value> = serde_json::from_str(output)
        .map_err(|error| InferenceTransportError::InvalidJson(error.to_string()))?;
    if documents.len() != 1 {
        return Err(InferenceTransportError::InvalidContainerCount);
    }

    let container = &documents[0];
    let host = container
        .get("HostConfig")
        .ok_or(InferenceTransportError::MissingField("HostConfig"))?;
    let network_mode = host.get("NetworkMode").and_then(Value::as_str).ok_or(
        InferenceTransportError::MissingField("HostConfig.NetworkMode"),
    )?;
    if network_mode == "host"
        || network_mode == "none"
        || network_mode.starts_with("container:")
        || network_mode.is_empty()
    {
        return Err(InferenceTransportError::UnsafeNetworkMode);
    }
    if let Some(expected) = expected_network {
        if network_mode != expected {
            return Err(InferenceTransportError::WrongNetwork);
        }
        let networks = container
            .pointer("/NetworkSettings/Networks")
            .and_then(Value::as_object)
            .ok_or(InferenceTransportError::UnexpectedNetworkAttachment)?;
        if networks.len() != 1 || !networks.contains_key(expected) {
            return Err(InferenceTransportError::UnexpectedNetworkAttachment);
        }
    }

    let host_bindings = host
        .get("PortBindings")
        .ok_or(InferenceTransportError::MissingField(
            "HostConfig.PortBindings",
        ))?;
    let settings = container
        .get("NetworkSettings")
        .ok_or(InferenceTransportError::MissingField("NetworkSettings"))?;
    let effective_bindings = settings
        .get("Ports")
        .ok_or(InferenceTransportError::MissingField(
            "NetworkSettings.Ports",
        ))?;

    let requested = parse_binding(host_bindings, true)?;
    let effective = parse_binding(effective_bindings, false)?;
    if requested.host_ip != effective.host_ip
        || requested
            .host_port
            .is_some_and(|port| Some(port) != effective.host_port)
    {
        return Err(InferenceTransportError::PortMappingMismatch);
    }
    let host_port = effective
        .host_port
        .ok_or(InferenceTransportError::InvalidHostPort)?;

    Ok(format!("http://127.0.0.1:{host_port}"))
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedPortBinding {
    host_ip: String,
    host_port: Option<u16>,
}

fn parse_binding(
    bindings: &Value,
    allow_ephemeral_request: bool,
) -> Result<ParsedPortBinding, InferenceTransportError> {
    let object = bindings
        .as_object()
        .ok_or(InferenceTransportError::UnexpectedPortBindings)?;
    if object.len() != 1 {
        return Err(InferenceTransportError::UnexpectedPortBindings);
    }

    let entries = object
        .get(INFERENCE_PORT_KEY)
        .and_then(Value::as_array)
        .ok_or(InferenceTransportError::UnexpectedPortBindings)?;
    if entries.len() != 1 {
        return Err(InferenceTransportError::UnexpectedPortBindings);
    }

    let entry = &entries[0];
    let host_ip = entry
        .get("HostIp")
        .and_then(Value::as_str)
        .ok_or(InferenceTransportError::NonLoopbackBinding)?;
    if host_ip != "127.0.0.1" {
        return Err(InferenceTransportError::NonLoopbackBinding);
    }

    let raw_port = entry
        .get("HostPort")
        .and_then(Value::as_str)
        .ok_or(InferenceTransportError::InvalidHostPort)?;
    let host_port = if allow_ephemeral_request && raw_port.is_empty() {
        None
    } else {
        Some(
            raw_port
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or(InferenceTransportError::InvalidHostPort)?,
        )
    };

    Ok(ParsedPortBinding {
        host_ip: host_ip.to_owned(),
        host_port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inspect(host_ip: &str, host_port: &str) -> String {
        json!([{
            "HostConfig": {
                "NetworkMode": "qwark-inference-test",
                "PortBindings": {
                    "8080/tcp": [{"HostIp": host_ip, "HostPort": host_port}]
                }
            },
            "NetworkSettings": {
                "Ports": {
                    "8080/tcp": [{"HostIp": host_ip, "HostPort": host_port}]
                },
                "Networks": {
                    "qwark-inference-test": {}
                }
            }
        }])
        .to_string()
    }

    #[test]
    fn resolves_ephemeral_loopback_mapping() {
        assert_eq!(
            endpoint_from_inspect_json(&inspect("127.0.0.1", "49152")).unwrap(),
            "http://127.0.0.1:49152"
        );
    }

    #[test]
    fn requires_exactly_the_expected_inference_network() {
        let output = inspect("127.0.0.1", "49152");
        assert!(endpoint_from_inspect_json_for_network(&output, "qwark-inference-test").is_ok());
        assert_eq!(
            endpoint_from_inspect_json_for_network(&output, "qwark-another-network"),
            Err(InferenceTransportError::WrongNetwork)
        );

        let mut document: Value = serde_json::from_str(&output).unwrap();
        document[0]["NetworkSettings"]["Networks"]["qwark-extra"] = json!({});
        assert_eq!(
            endpoint_from_inspect_json_for_network(&document.to_string(), "qwark-inference-test"),
            Err(InferenceTransportError::UnexpectedNetworkAttachment)
        );
    }

    #[test]
    fn rejects_wildcard_and_non_loopback_bindings() {
        assert_eq!(
            endpoint_from_inspect_json(&inspect("0.0.0.0", "49152")),
            Err(InferenceTransportError::NonLoopbackBinding)
        );
        assert_eq!(
            endpoint_from_inspect_json(&inspect("192.168.1.10", "49152")),
            Err(InferenceTransportError::NonLoopbackBinding)
        );
    }

    #[test]
    fn resolves_docker_assigned_ephemeral_host_port() {
        let mut document: Value = serde_json::from_str(&inspect("127.0.0.1", "")).unwrap();
        document[0]["NetworkSettings"]["Ports"]["8080/tcp"][0]["HostPort"] =
            json!("49153");
        assert_eq!(
            endpoint_from_inspect_json(&document.to_string()).unwrap(),
            "http://127.0.0.1:49153"
        );
    }

    #[test]
    fn rejects_mismatched_explicit_host_port_request() {
        let mut document: Value = serde_json::from_str(&inspect("127.0.0.1", "49152")).unwrap();
        document[0]["NetworkSettings"]["Ports"]["8080/tcp"][0]["HostPort"] =
            json!("49153");
        assert_eq!(
            endpoint_from_inspect_json(&document.to_string()),
            Err(InferenceTransportError::PortMappingMismatch)
        );
    }

    #[test]
    fn rejects_zero_or_invalid_host_ports() {
        assert_eq!(
            endpoint_from_inspect_json(&inspect("127.0.0.1", "0")),
            Err(InferenceTransportError::InvalidHostPort)
        );
        assert_eq!(
            endpoint_from_inspect_json(&inspect("127.0.0.1", "not-a-port")),
            Err(InferenceTransportError::InvalidHostPort)
        );
    }

    #[test]
    fn rejects_extra_or_missing_published_ports() {
        let mut document: Value = serde_json::from_str(&inspect("127.0.0.1", "49152")).unwrap();
        document[0]["HostConfig"]["PortBindings"]["9000/tcp"] =
            json!([{"HostIp": "127.0.0.1", "HostPort": "49153"}]);
        assert_eq!(
            endpoint_from_inspect_json(&document.to_string()),
            Err(InferenceTransportError::UnexpectedPortBindings)
        );

        document[0]["HostConfig"]["PortBindings"] = json!({});
        assert_eq!(
            endpoint_from_inspect_json(&document.to_string()),
            Err(InferenceTransportError::UnexpectedPortBindings)
        );
    }

    #[test]
    fn rejects_host_none_and_container_network_modes() {
        for mode in ["host", "none", "container:abc", ""] {
            let mut document: Value = serde_json::from_str(&inspect("127.0.0.1", "49152")).unwrap();
            document[0]["HostConfig"]["NetworkMode"] = json!(mode);
            assert_eq!(
                endpoint_from_inspect_json(&document.to_string()),
                Err(InferenceTransportError::UnsafeNetworkMode)
            );
        }
    }

    #[test]
    fn rejects_mismatched_effective_mapping() {
        let mut document: Value = serde_json::from_str(&inspect("127.0.0.1", "49152")).unwrap();
        document[0]["NetworkSettings"]["Ports"]["8080/tcp"][0]["HostPort"] = json!("49153");
        assert_eq!(
            endpoint_from_inspect_json(&document.to_string()),
            Err(InferenceTransportError::PortMappingMismatch)
        );
    }
}
