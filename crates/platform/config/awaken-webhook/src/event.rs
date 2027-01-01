//! The webhook event wire shape, byte-compatible with Claude Managed Agents:
//! a thin envelope carrying the event `type` + object `id`, and — crucially for
//! the org/workspace alignment (ADR-0048) — both `organization_id` and
//! `workspace_id` stamped in `data`, resolved at the edge (authz is a
//! cross-cutting aspect; the core session stores no tenancy). The receiver GETs
//! the full object by id; the event carries only the key.
//!
//! ```json
//! { "type": "event", "id": "event_01ABC", "created_at": "…",
//!   "data": { "type": "session.status_idled", "id": "sesn_01XYZ",
//!             "organization_id": "org_…", "workspace_id": "wrkspc_…" } }
//! ```

use serde::{Deserialize, Serialize};

/// The `data` block: which resource changed, and the tenancy it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEventData {
    /// The event kind from the webhook lifecycle catalog, e.g. `session.status_idled`
    /// (Anthropic's official set — a distinct vocabulary from the SSE `OutboundKind`
    /// stream names, which stay present-tense like `session.status_idle`).
    #[serde(rename = "type")]
    pub event_type: String,
    /// The id of the object the event is about (session id, agent id, …).
    /// Deprecated in SDK 1.21.0 in favor of the resource-specific `*_id` field
    /// below, which always carries the same value.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_storage_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_store_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Required by the three `session.thread_*` catalog entries and absent from
    /// every other event kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_credential_id: Option<String>,
    /// The owning organization — present only in a cloud deployment with a real
    /// Org (ADR-0048 D4); omitted self-hosted, where the chain roots at workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
    /// The owning workspace — resolved at the edge and stamped here (the core
    /// session record is tenancy-agnostic).
    pub workspace_id: String,
}

/// The event envelope delivered to a subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEvent {
    /// Always `"event"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The unique event id (`event_…`) — also the `webhook-id` delivery header, so
    /// a receiver dedupes at-least-once retries by it.
    pub id: String,
    /// RFC-3339 creation time.
    pub created_at: String,
    pub data: WebhookEventData,
}

impl WebhookEvent {
    /// Build an event for `event_type` about `object_id`, owned by `workspace_id`
    /// (and optionally `organization_id`).
    pub fn new(
        id: impl Into<String>,
        created_at: impl Into<String>,
        event_type: impl Into<String>,
        object_id: impl Into<String>,
        workspace_id: impl Into<String>,
        organization_id: Option<String>,
    ) -> Self {
        let event_type = event_type.into();
        let object_id = object_id.into();
        let mut data = WebhookEventData {
            event_type,
            id: object_id.clone(),
            agent_id: None,
            deployment_id: None,
            deployment_run_id: None,
            environment_id: None,
            external_key_id: None,
            external_storage_id: None,
            memory_store_id: None,
            session_id: None,
            session_thread_id: None,
            user_profile_id: None,
            vault_id: None,
            vault_credential_id: None,
            organization_id,
            workspace_id: workspace_id.into(),
        };
        match data.event_type.split('.').next() {
            Some("agent") => data.agent_id = Some(object_id),
            Some("deployment") => data.deployment_id = Some(object_id),
            Some("deployment_run") => data.deployment_run_id = Some(object_id),
            Some("environment") => data.environment_id = Some(object_id),
            Some("external_key") => data.external_key_id = Some(object_id),
            Some("external_storage") => data.external_storage_id = Some(object_id),
            Some("memory_store") => data.memory_store_id = Some(object_id),
            Some("session") => data.session_id = Some(object_id),
            Some("user_profile") => data.user_profile_id = Some(object_id),
            Some("vault") => data.vault_id = Some(object_id),
            Some("vault_credential") => data.vault_credential_id = Some(object_id),
            _ => {}
        }
        Self {
            kind: "event".to_string(),
            id: id.into(),
            created_at: created_at.into(),
            data,
        }
    }

    /// Attach the required thread id for a `session.thread_*` lifecycle event.
    /// Keeping this as structured data (rather than encoding it in the event id)
    /// makes the signed body compatible with the official SDK discriminated union.
    #[must_use]
    pub fn with_session_thread_id(mut self, session_thread_id: impl Into<String>) -> Self {
        self.data.session_thread_id = Some(session_thread_id.into());
        self
    }

    /// Validate event-specific fields before signing. The official webhook union
    /// requires `session_thread_id` on exactly the three thread lifecycle events.
    pub fn validate(&self) -> Result<(), &'static str> {
        let is_thread_event = matches!(
            self.data.event_type.as_str(),
            "session.thread_created" | "session.thread_idled" | "session.thread_terminated"
        );
        match (is_thread_event, self.data.session_thread_id.as_deref()) {
            (true, Some(id)) if !id.is_empty() => Ok(()),
            (true, _) => Err("session thread webhook requires session_thread_id"),
            (false, None) => Ok(()),
            (false, Some(_)) => Err("non-thread webhook must omit session_thread_id"),
        }
    }

    /// The canonical JSON body that is both delivered and signed.
    pub fn to_body(&self) -> String {
        serde_json::to_string(self).expect("webhook event serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_hosted_event_omits_org_and_keeps_workspace() {
        let ev = WebhookEvent::new(
            "event_1",
            "2026-07-09T00:00:00Z",
            "session.status_idled",
            "sesn_1",
            "wrkspc_acme",
            None,
        );
        let v: serde_json::Value = serde_json::from_str(&ev.to_body()).unwrap();
        assert_eq!(v["type"], "event");
        assert_eq!(v["data"]["type"], "session.status_idled");
        assert_eq!(v["data"]["id"], "sesn_1");
        assert_eq!(v["data"]["session_id"], "sesn_1");
        assert_eq!(v["data"]["workspace_id"], "wrkspc_acme");
        assert!(
            v["data"].get("organization_id").is_none(),
            "self-hosted omits org"
        );
    }

    #[test]
    fn cloud_event_stamps_org_and_workspace() {
        let ev = WebhookEvent::new(
            "event_2",
            "2026-07-09T00:00:00Z",
            "agent.created",
            "agent_1",
            "wrkspc_acme",
            Some("org_root".to_string()),
        );
        let v: serde_json::Value = serde_json::from_str(&ev.to_body()).unwrap();
        assert_eq!(v["data"]["agent_id"], "agent_1");
        assert_eq!(v["data"]["organization_id"], "org_root");
        assert_eq!(v["data"]["workspace_id"], "wrkspc_acme");
    }

    #[test]
    fn thread_event_carries_the_official_required_thread_id() {
        let ev = WebhookEvent::new(
            "event_thread",
            "2026-07-09T00:00:00Z",
            "session.thread_idled",
            "sesn_1",
            "wrkspc_acme",
            Some("org_root".to_string()),
        )
        .with_session_thread_id("sthr_1");
        let value: serde_json::Value = serde_json::from_str(&ev.to_body()).unwrap();
        assert_eq!(value["data"]["session_thread_id"], "sthr_1");
        assert_eq!(ev.validate(), Ok(()));
    }

    #[test]
    fn event_specific_thread_field_validation_fails_closed() {
        let missing = WebhookEvent::new(
            "event_missing",
            "2026-07-09T00:00:00Z",
            "session.thread_terminated",
            "sesn_1",
            "wrkspc_acme",
            None,
        );
        assert_eq!(
            missing.validate(),
            Err("session thread webhook requires session_thread_id")
        );

        let misplaced = WebhookEvent::new(
            "event_misplaced",
            "2026-07-09T00:00:00Z",
            "session.status_idled",
            "sesn_1",
            "wrkspc_acme",
            None,
        )
        .with_session_thread_id("sthr_1");
        assert_eq!(
            misplaced.validate(),
            Err("non-thread webhook must omit session_thread_id")
        );
    }

    #[test]
    fn an_event_round_trips_through_deserialize() {
        // The wire body a receiver parses must deserialize back to the same event —
        // the `Deserialize` derive is exercised, so a `serde(rename)` drift is caught.
        // Also pins `session.status_terminated`, a catalog entry no test touched.
        let ev = WebhookEvent::new(
            "event_9",
            "2026-07-09T00:00:00Z",
            "session.status_terminated",
            "sesn_9",
            "wrkspc_acme",
            Some("org_root".to_string()),
        );
        let back: WebhookEvent = serde_json::from_str(&ev.to_body()).expect("body deserializes");
        assert_eq!(back, ev, "serialize→deserialize is lossless");
        assert_eq!(back.data.event_type, "session.status_terminated");
        assert_eq!(back.data.organization_id.as_deref(), Some("org_root"));
    }

    #[test]
    fn a_future_field_is_tolerated_on_deserialize() {
        // Forward compatibility: a consumer on this version must still parse a body
        // the catalog grew another field on (no `deny_unknown_fields`).
        let body = r#"{"type":"event","id":"event_1","created_at":"2026-07-09T00:00:00Z",
            "data":{"type":"session.status_idled","id":"sesn_1","workspace_id":"wrkspc_a",
            "future_catalog_field":"future"}}"#;
        let ev: WebhookEvent = serde_json::from_str(body).expect("unknown fields are tolerated");
        assert_eq!(ev.data.workspace_id, "wrkspc_a");
        assert_eq!(ev.data.event_type, "session.status_idled");
        // A self-hosted body (no organization_id) deserializes org as None.
        assert!(ev.data.organization_id.is_none());
    }
}
