// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: One closed wire shape carries the authenticated Worker identity,
// @formal reason: Create payload and exact predecessor for Seal. The Coordinator
// @formal reason: validates that identity and grants each operation at its existing gate.
//! Ephemeral Kubernetes Create broker payloads; object bytes may hold Secrets.
//! They are never durable ticket, debug or error values.

use awaken_provisioning_contract::SandboxEffectFence;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const K8S_CREATE_PATH: &str = "/v1/worker/k8s/create";
pub const K8S_CREATE_SEAL_PATH: &str = "/v1/worker/k8s/create/seal";

/// The Worker can send a borrowed identity. The broker decodes the same
/// envelope with its owned, authenticated identity type.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct K8sCreateWire<Identity> {
    pub wire_version: u8,
    pub identity: Identity,
    pub create: K8sCreateRequest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct K8sSealWire<Identity> {
    pub wire_version: u8,
    pub identity: Identity,
    pub scope: String,
    pub predecessor: SandboxEffectFence,
    pub expected_pod_name: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct K8sCreateRequest {
    pub path: String,
    pub object: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct K8sCreateResponse {
    pub status: u16,
    pub object: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::K8S_CREATE_WIRE_VERSION;
    use serde_json::json;

    #[test]
    fn worker_create_envelopes_keep_the_existing_closed_wire_shape() {
        // W1 borrowed client identity + original fields -> the exact v2 JSON
        // accepted by the broker's owned identity. W2 an unknown outer field
        // -> decoding fails before either operation reaches the broker.
        let identity = "worker";
        let create = K8sCreateRequest {
            path: "/api/v1/namespaces/cell/pods".into(),
            object: json!({"metadata": {"name": "sandbox"}}),
        };
        let mut request = serde_json::to_value(K8sCreateWire {
            wire_version: K8S_CREATE_WIRE_VERSION,
            identity,
            create: create.clone(),
        })
        .unwrap();
        assert_eq!(
            request,
            json!({"wire_version": 2, "identity": "worker", "create": create}),
        );
        assert_eq!(
            serde_json::from_value::<K8sCreateWire<String>>(request.clone())
                .unwrap()
                .identity,
            identity,
        );
        request["extra"] = json!(true);
        assert!(serde_json::from_value::<K8sCreateWire<String>>(request).is_err());

        let predecessor = SandboxEffectFence::new("create", "owner", "boot", 1, 1000).unwrap();
        let mut seal = serde_json::to_value(K8sSealWire {
            wire_version: K8S_CREATE_WIRE_VERSION,
            identity,
            scope: "session".into(),
            predecessor: predecessor.clone(),
            expected_pod_name: "sandbox".into(),
        })
        .unwrap();
        assert_eq!(
            seal,
            json!({
                "wire_version": 2,
                "identity": "worker",
                "scope": "session",
                "predecessor": predecessor,
                "expected_pod_name": "sandbox",
            }),
        );
        assert_eq!(
            serde_json::from_value::<K8sSealWire<String>>(seal.clone())
                .unwrap()
                .predecessor,
            predecessor,
        );
        seal["extra"] = json!(true);
        assert!(serde_json::from_value::<K8sSealWire<String>>(seal).is_err());
    }
}
