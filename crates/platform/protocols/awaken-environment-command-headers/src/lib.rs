// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Projects existing committed Environment facts into the original four HTTP headers;
// @formal reason: this is protocol presentation, not a new commit/recovery owner or a formal proof.
//! HTTP presentation of existing Environment commitment facts (ADR-0072).
//! No status/body mapping, command execution or registration recovery lives here.

use http::{HeaderMap, HeaderValue};

pub const COMMAND_STATUS: &str = "x-awaken-command-status";
pub const ENVIRONMENT_ID: &str = "x-awaken-environment-id";
pub const ENVIRONMENT_REVISION: &str = "x-awaken-environment-revision";
pub const SHOULD_RETRY: &str = "x-should-retry";

/// Preserve exact revision text; a legacy receipt may know only its identity.
#[must_use]
pub fn committed_environment_headers(id: Option<&str>, revision: Option<u64>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(id) = id {
        headers.insert(COMMAND_STATUS, HeaderValue::from_static("committed"));
        if let Ok(value) = HeaderValue::from_str(id) {
            headers.insert(ENVIRONMENT_ID, value);
        }
        if let Some(revision) = revision {
            headers.insert(ENVIRONMENT_REVISION, HeaderValue::from(revision));
        }
        headers.insert(SHOULD_RETRY, HeaderValue::from_static("false"));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_receipt_decision_table_preserves_the_existing_wire() {
        // C1 known commit identity; C2 original revision; C3 safe header value.
        // R1 !C1 -> no commitment/retry headers, even with C2.
        // R2 C1+C2+C3 -> all four headers, exact u64 text (never float).
        // R3 C1+!C2+C3 -> legacy identity, no fabricated revision.
        // R4 C1+!C3 -> omit unsafe id, retain original commit/retry facts.
        for revision in [None, Some(7)] {
            assert!(committed_environment_headers(None, revision).is_empty());
        }
        let headers = committed_environment_headers(Some("env_original"), Some(u64::MAX));
        assert_eq!(headers.len(), 4);
        assert_eq!(headers[COMMAND_STATUS], "committed");
        assert_eq!(headers[ENVIRONMENT_ID], "env_original");
        assert_eq!(headers[ENVIRONMENT_REVISION], "18446744073709551615");
        assert_eq!(headers[SHOULD_RETRY], "false");
        let legacy = committed_environment_headers(Some("env_legacy"), None);
        assert_eq!(legacy.len(), 3);
        assert_eq!(legacy[ENVIRONMENT_ID], "env_legacy");
        assert!(legacy.get(ENVIRONMENT_REVISION).is_none());
        let unsafe_id = committed_environment_headers(Some("bad\r\nheader"), None);
        assert_eq!(unsafe_id[COMMAND_STATUS], "committed");
        assert_eq!(unsafe_id[SHOULD_RETRY], "false");
        assert!(unsafe_id.get(ENVIRONMENT_ID).is_none());
    }
}
