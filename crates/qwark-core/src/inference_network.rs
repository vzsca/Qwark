use serde_json::Value;
use thiserror::Error;

const NETWORK_PREFIX: &str = "qwark-inf-";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum InferenceNetworkError {
    #[error("invalid approval identifier")]
    InvalidApprovalId,
    #[error("invalid component identifier")]
    InvalidComponentId,
    #[error("Docker inspect returned invalid network JSON: {0}")]
    InvalidJson(String),
    #[error("Docker inspect must return exactly one network")]
    InvalidNetworkCount,
    #[error("Docker network does not match the Core-owned internal bridge policy")]
    PolicyMismatch,
    #[error("Docker network inspect does not contain a valid container attachment map")]
    InvalidAttachments,
    #[error("Docker Engine 28.3.3 or newer is required for loopback-published inference ports")]
    EngineTooOld,
    #[error("Docker Engine returned an invalid version string")]
    InvalidEngineVersion,
}

/// Derive a unique network name from a one-time approval ID.
/// The ID is validated before it becomes part of a Docker resource name.
pub fn network_name(approval_id: &str) -> Result<String, InferenceNetworkError> {
    let Some(suffix) = approval_id.strip_prefix("ap-") else {
        return Err(InferenceNetworkError::InvalidApprovalId);
    };
    if suffix.len() != 32 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(InferenceNetworkError::InvalidApprovalId);
    }
    Ok(format!("{NETWORK_PREFIX}{approval_id}"))
}

/// Build a dedicated, non-attachable internal bridge network.
pub fn create_network_args(
    component_id: &str,
    approval_id: &str,
) -> Result<Vec<String>, InferenceNetworkError> {
    if component_id.is_empty()
        || component_id.len() > 64
        || !component_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(InferenceNetworkError::InvalidComponentId);
    }
    let name = network_name(approval_id)?;
    Ok(vec![
        "network".into(),
        "create".into(),
        "--driver=bridge".into(),
        "--internal".into(),
        "--opt=com.docker.network.bridge.gateway_mode_ipv4=isolated".into(),
        "--label=qwark.managed=true".into(),
        format!("--label=qwark.component={component_id}"),
        format!("--label=qwark.approval={approval_id}"),
        "--label=qwark.workload=inference".into(),
        name,
    ])
}

/// Verify Docker's effective network configuration and Core ownership labels.
pub fn validate_network_inspect_json(
    output: &str,
    expected_name: &str,
    component_id: &str,
    approval_id: &str,
) -> Result<(), InferenceNetworkError> {
    let documents: Vec<Value> = serde_json::from_str(output)
        .map_err(|error| InferenceNetworkError::InvalidJson(error.to_string()))?;
    if documents.len() != 1 {
        return Err(InferenceNetworkError::InvalidNetworkCount);
    }
    let network = &documents[0];
    let labels = network.get("Labels");
    let label_matches = |key: &str, expected: &str| {
        labels
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            == Some(expected)
    };
    let valid = network.get("Name").and_then(Value::as_str) == Some(expected_name)
        && network.get("Driver").and_then(Value::as_str) == Some("bridge")
        && network.get("Scope").and_then(Value::as_str) == Some("local")
        && network.get("Internal").and_then(Value::as_bool) == Some(true)
        && network.get("Attachable").and_then(Value::as_bool) == Some(false)
        && network.get("Ingress").and_then(Value::as_bool) == Some(false)
        && network
            .get("Options")
            .and_then(|options| options.get("com.docker.network.bridge.gateway_mode_ipv4"))
            .and_then(Value::as_str)
            == Some("isolated")
        && label_matches("qwark.managed", "true")
        && label_matches("qwark.component", component_id)
        && label_matches("qwark.approval", approval_id)
        && label_matches("qwark.workload", "inference");
    if valid {
        Ok(())
    } else {
        Err(InferenceNetworkError::PolicyMismatch)
    }
}

/// Return true only when the inspected network is a correctly labelled Qwark
/// inference network and Docker reports an explicit, empty attachment map.
pub fn is_orphaned_network_inspect_json(
    output: &str,
    expected_name: &str,
    component_id: &str,
    approval_id: &str,
) -> Result<bool, InferenceNetworkError> {
    validate_network_inspect_json(output, expected_name, component_id, approval_id)?;
    let documents: Vec<Value> = serde_json::from_str(output)
        .map_err(|error| InferenceNetworkError::InvalidJson(error.to_string()))?;
    let containers = documents[0]
        .get("Containers")
        .ok_or(InferenceNetworkError::InvalidAttachments)?;
    match containers {
        // Docker Engine may serialize an empty attachment collection as null.
        Value::Null => Ok(true),
        Value::Object(containers) => Ok(containers.is_empty()),
        _ => Err(InferenceNetworkError::InvalidAttachments),
    }
}

/// Fail closed on Docker Engine versions affected by localhost port publishing
/// exposure. Accepts version strings such as "28.0.0" and "28.0.0-ce".
pub fn validate_engine_version(version: &str) -> Result<(), InferenceNetworkError> {
    let mut parts = version.split('.');
    let major = parse_version_part(parts.next())?;
    let minor = parse_version_part(parts.next())?;
    let patch = parse_version_part(parts.next())?;
    if (major, minor, patch) >= (28, 3, 3) {
        Ok(())
    } else {
        Err(InferenceNetworkError::EngineTooOld)
    }
}

fn parse_version_part(part: Option<&str>) -> Result<u64, InferenceNetworkError> {
    let digits: String = part
        .unwrap_or_default()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return Err(InferenceNetworkError::InvalidEngineVersion);
    }
    digits
        .parse()
        .map_err(|_| InferenceNetworkError::InvalidEngineVersion)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMPONENT: &str = "test-component";
    const APPROVAL: &str = "ap-0123456789abcdef0123456789abcdef";

    fn inspect_network() -> String {
        json!([{
            "Name": network_name(APPROVAL).unwrap(),
            "Driver": "bridge",
            "Scope": "local",
            "Internal": true,
            "Attachable": false,
            "Ingress": false,
            "Options": {
                "com.docker.network.bridge.gateway_mode_ipv4": "isolated"
            },
            "Labels": {
                "qwark.managed": "true",
                "qwark.component": COMPONENT,
                "qwark.approval": APPROVAL,
                "qwark.workload": "inference"
            }
        }])
        .to_string()
    }

    #[test]
    fn creates_unique_approval_scoped_network_names() {
        assert_eq!(
            network_name(APPROVAL).unwrap(),
            "qwark-inf-ap-0123456789abcdef0123456789abcdef"
        );
        assert!(network_name("ap-invalid").is_err());
    }

    #[test]
    fn creates_only_internal_non_attachable_bridge_networks() {
        let args = create_network_args(COMPONENT, APPROVAL).unwrap();
        assert!(args.iter().any(|arg| arg == "--driver=bridge"));
        assert!(args.iter().any(|arg| arg == "--internal"));
        assert!(
            args.iter()
                .any(|arg| { arg == "--opt=com.docker.network.bridge.gateway_mode_ipv4=isolated" })
        );
        assert!(!args.iter().any(|arg| arg == "--attachable"));
        assert_eq!(args.last().unwrap(), &network_name(APPROVAL).unwrap());
    }

    #[test]
    fn validates_owned_internal_bridge_network() {
        assert!(
            validate_network_inspect_json(
                &inspect_network(),
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_non_internal_or_foreign_networks() {
        let mut network: Value = serde_json::from_str(&inspect_network()).unwrap();
        network[0]["Internal"] = json!(false);
        assert_eq!(
            validate_network_inspect_json(
                &network.to_string(),
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            ),
            Err(InferenceNetworkError::PolicyMismatch)
        );
    }

    #[test]
    fn identifies_only_owned_networks_with_an_explicit_empty_attachment_map() {
        let mut network: Value = serde_json::from_str(&inspect_network()).unwrap();
        network[0]["Containers"] = json!({});
        assert!(
            is_orphaned_network_inspect_json(
                &network.to_string(),
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            )
            .unwrap()
        );

        network[0]["Containers"] = json!({
            "container-id": {
                "Name": "qwark-inference",
                "EndpointID": "endpoint"
            }
        });
        assert!(
            !is_orphaned_network_inspect_json(
                &network.to_string(),
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            )
            .unwrap()
        );
    }

    #[test]
    fn treats_docker_null_attachment_collection_as_empty() {
        let mut network: Value = serde_json::from_str(&inspect_network()).unwrap();
        network[0]["Containers"] = Value::Null;
        assert!(
            is_orphaned_network_inspect_json(
                &network.to_string(),
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            )
            .unwrap()
        );
    }

    #[test]
    fn refuses_to_classify_networks_without_attachment_metadata_as_orphans() {
        let network = inspect_network();
        assert_eq!(
            is_orphaned_network_inspect_json(
                &network,
                &network_name(APPROVAL).unwrap(),
                COMPONENT,
                APPROVAL
            ),
            Err(InferenceNetworkError::InvalidAttachments)
        );
    }

    #[test]
    fn requires_docker_engine_28_3_3_or_newer() {
        assert!(validate_engine_version("28.3.3").is_ok());
        assert!(validate_engine_version("28.4.0").is_ok());
        assert!(validate_engine_version("28.3.3-ce").is_ok());
        assert_eq!(
            validate_engine_version("28.3.2"),
            Err(InferenceNetworkError::EngineTooOld)
        );
        assert_eq!(
            validate_engine_version("27.5.1"),
            Err(InferenceNetworkError::EngineTooOld)
        );
        assert_eq!(
            validate_engine_version("unknown"),
            Err(InferenceNetworkError::InvalidEngineVersion)
        );
    }
}
