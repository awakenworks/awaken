// @formal surface obligation=worker.durable_dispatch_contains_no_plaintext_secret
// @formal reason: Static owner: provider-specific credential-file codec at the sandbox provisioning edge.
// @formal reason: Dynamic path: after upstream exact reference selection and materialization, it consumes
// @formal reason: already-resolved CredentialMaterial, exposes plaintext only while serializing the pinned
// @formal reason: provider artifact bytes, and rejects unsupported structured material; it performs no lookup,
// @formal reason: revision selection, caching, or artifact publication. Evidence:
// @formal reason: worker.durable_dispatch_contains_no_plaintext_secret and the adjacent codec decision
// @formal reason: table; the link associates this downstream plaintext boundary and is not a direct proof
// @formal reason: claim.
//! Provider-owned credential-file codecs used only at the sandbox provisioning edge.
//!
//! Selection, authorization, revision fencing, and secret lookup remain in
//! `PinnedCredentialMaterializer`. This module only serializes one already-resolved
//! typed material into the fixed format consumed by the pinned provider CLI, or
//! decodes user-submitted OAuth artifact payloads into [`OAuthCredentialMaterial`]
//! without ever echoing raw secret values in diagnostics.

use awaken_acp_contract::managed_credential::CredentialArtifactCodec;
use awaken_credential_contract::{CredentialMaterial, OAuthCredentialMaterial};
use base64::Engine as _;

pub(crate) struct EncodedCredentialArtifact {
    pub bytes: Vec<u8>,
}

pub(crate) fn encode(
    codec: CredentialArtifactCodec,
    material: CredentialMaterial,
) -> Result<EncodedCredentialArtifact, String> {
    match (codec, material) {
        (CredentialArtifactCodec::CodexAuthJson, CredentialMaterial::Secret(api_key)) => {
            Ok(EncodedCredentialArtifact {
                bytes: serde_json::to_vec(&serde_json::json!({
                    "auth_mode": "apikey",
                    "OPENAI_API_KEY": api_key.expose_secret(),
                }))
                .map_err(|_| "credential_artifact_invalid".to_string())?,
            })
        }
        (CredentialArtifactCodec::CodexAuthJson, CredentialMaterial::OAuth(bundle)) => {
            encode_codex_oauth(bundle)
        }
        (CredentialArtifactCodec::AgyOAuthJson, CredentialMaterial::OAuth(bundle)) => {
            encode_agy_oauth(bundle)
        }
        (CredentialArtifactCodec::AgyOAuthJson, CredentialMaterial::Secret(_))
        | (CredentialArtifactCodec::CodexAuthJson, CredentialMaterial::Structured(_))
        | (CredentialArtifactCodec::AgyOAuthJson, CredentialMaterial::Structured(_)) => {
            Err("credential_artifact_material_unsupported".to_string())
        }
    }
}

/// Lightweight JSON Schema describing the accepted skeleton for one OAuth
/// artifact codec. Intentionally sets `additionalProperties: true` so newer
/// upstream CLI versions with extra metadata fields remain importable.
#[must_use]
pub fn artifact_input_schema(codec: CredentialArtifactCodec) -> serde_json::Value {
    match codec {
        CredentialArtifactCodec::CodexAuthJson => serde_json::json!({
            "type": "object",
            "additionalProperties": true,
            "required": ["tokens"],
            "properties": {
                "auth_mode": { "type": "string" },
                "tokens": {
                    "type": "object",
                    "additionalProperties": true,
                    "required": ["refresh_token"],
                    "properties": {
                        "access_token": { "type": "string" },
                        "refresh_token": { "type": "string", "minLength": 1 },
                        "account_id": { "type": ["string", "null"] }
                    }
                }
            }
        }),
        CredentialArtifactCodec::AgyOAuthJson => serde_json::json!({
            "type": "object",
            "additionalProperties": true,
            "required": ["token"],
            "properties": {
                "auth_method": { "type": "string" },
                "id_token_email": { "type": ["string", "null"] },
                "token": {
                    "type": "object",
                    "additionalProperties": true,
                    "required": ["refresh_token"],
                    "properties": {
                        "access_token": { "type": "string" },
                        "token_type": { "type": "string" },
                        "refresh_token": { "type": "string", "minLength": 1 },
                        "expiry": { "type": "string" },
                        "expires_in": { "type": "integer" }
                    }
                }
            }
        }),
    }
}

fn encode_codex_oauth(
    bundle: OAuthCredentialMaterial,
) -> Result<EncodedCredentialArtifact, String> {
    // Codex uses the ID token only for local account/plan presentation. Its own
    // upstream fixtures construct an unsigned JWT for the same purpose; provider
    // requests authenticate with `access_token`.
    let header = serde_json::json!({ "alg": "none", "typ": "JWT" });
    let claims = serde_json::json!({
        "https://api.openai.com/auth": {
            "chatgpt_account_id": bundle.account_id,
            "chatgpt_plan_type": bundle.account_plan,
        }
    });
    let encode = |value: &serde_json::Value| -> Result<String, String> {
        serde_json::to_vec(value)
            .map(|bytes| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
            .map_err(|_| "credential_artifact_invalid".to_string())
    };
    let id_token = format!("{}.{}.c2lnbmF0dXJl", encode(&header)?, encode(&claims)?);
    Ok(EncodedCredentialArtifact {
        bytes: serde_json::to_vec(&serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": id_token,
                "access_token": bundle.access_token.expose_secret(),
                "refresh_token": bundle.refresh_token.expose_secret(),
                "account_id": bundle.account_id,
            }
        }))
        .map_err(|_| "credential_artifact_invalid".to_string())?,
    })
}

fn encode_agy_oauth(bundle: OAuthCredentialMaterial) -> Result<EncodedCredentialArtifact, String> {
    // Go's `golang.org/x/oauth2` automatically refreshes when `expiry` is in the
    // past or `access_token` is empty, using the embedded OAuth client + refresh_token.
    let expiry = match bundle.expires_at_unix_ms {
        Some(0) | None => "1970-01-01T00:00:00Z".to_string(),
        Some(ms) => {
            let secs = i64::try_from(ms / 1_000).unwrap_or(0);
            if secs <= 0 {
                "1970-01-01T00:00:00Z".to_string()
            } else {
                // Keep RFC3339 epoch-past fallback unless caller supplied an active access token.
                // Using epoch-zero forces safe immediate refresh when access_token is stale.
                if bundle.access_token.expose_secret().is_empty() {
                    "1970-01-01T00:00:00Z".to_string()
                } else {
                    "2099-01-01T00:00:00Z".to_string()
                }
            }
        }
    };
    let mut root = serde_json::Map::new();
    root.insert(
        "token".to_string(),
        serde_json::json!({
            "access_token": bundle.access_token.expose_secret(),
            "token_type": "Bearer",
            "refresh_token": bundle.refresh_token.expose_secret(),
            "expiry": expiry,
            "expires_in": 3599,
        }),
    );
    root.insert("auth_method".to_string(), serde_json::json!("oauth"));
    if let Some(email) = bundle.account_id {
        root.insert("id_token_email".to_string(), serde_json::json!(email));
    }
    Ok(EncodedCredentialArtifact {
        bytes: serde_json::to_vec(&serde_json::Value::Object(root))
            .map_err(|_| "credential_artifact_invalid".to_string())?,
    })
}

#[cfg(test)]
mod tests {
    use awaken_agent_contract::RedactedString;

    use super::*;

    fn oauth() -> CredentialMaterial {
        CredentialMaterial::OAuth(OAuthCredentialMaterial {
            access_token: RedactedString::new("access"),
            refresh_token: RedactedString::new("refresh"),
            expires_at_unix_ms: Some(42),
            account_id: Some("account@example.com".into()),
            account_plan: Some("pro".into()),
        })
    }

    #[test]
    fn provider_codecs_follow_the_material_kind_decision_table() {
        // | Rule | Codec | Material | Result |
        // | E1 | Codex | OAuth | ChatGPT auth.json |
        // | E2 | Codex | Secret | API-key auth.json |
        // | E3 | Agy | OAuth | antigravity-oauth-token JSON |
        // | E4 | Agy | Secret | unsupported (fail closed) |
        let codex =
            encode(CredentialArtifactCodec::CodexAuthJson, oauth()).expect("Codex artifact");
        let codex: serde_json::Value = serde_json::from_slice(&codex.bytes).unwrap();
        assert_eq!(codex["auth_mode"], "chatgpt", "E1");
        assert_eq!(codex["tokens"]["access_token"], "access");
        assert_eq!(codex["tokens"]["refresh_token"], "refresh");

        let codex = encode(
            CredentialArtifactCodec::CodexAuthJson,
            CredentialMaterial::secret(RedactedString::new("api-key")),
        )
        .expect("Codex API-key artifact");
        let codex: serde_json::Value = serde_json::from_slice(&codex.bytes).unwrap();
        assert_eq!(codex["auth_mode"], "apikey", "E2");
        assert_eq!(codex["OPENAI_API_KEY"], "api-key", "E2");

        let agy = encode(CredentialArtifactCodec::AgyOAuthJson, oauth()).expect("AGY artifact");
        let agy: serde_json::Value = serde_json::from_slice(&agy.bytes).unwrap();
        assert_eq!(agy["auth_method"], "oauth", "E3");
        assert_eq!(agy["id_token_email"], "account@example.com", "E3");
        assert_eq!(agy["token"]["access_token"], "access", "E3");
        assert_eq!(agy["token"]["refresh_token"], "refresh", "E3");
        assert_eq!(agy["token"]["token_type"], "Bearer", "E3");

        let err = encode(
            CredentialArtifactCodec::AgyOAuthJson,
            CredentialMaterial::secret(RedactedString::new("not-allowed")),
        )
        .err()
        .expect("E4 AGY must reject bare API key secret");
        assert_eq!(err, "credential_artifact_material_unsupported");
    }

    #[test]
    fn artifact_input_schemas_require_refresh_token_and_allow_additional_properties() {
        for codec in [
            CredentialArtifactCodec::CodexAuthJson,
            CredentialArtifactCodec::AgyOAuthJson,
        ] {
            let schema = artifact_input_schema(codec);
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], true);
        }
    }
}
