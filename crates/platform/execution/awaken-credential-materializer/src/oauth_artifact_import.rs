// @formal surface obligation=worker.durable_dispatch_contains_no_plaintext_secret
// @formal reason: Library-only OAuth credential artifact decoder for downstream Vault ingestion
// @formal reason: facades; consumes caller-supplied raw JSON strings, extracts only allowlisted
// @formal reason: OAuth fields into OAuthCredentialMaterial, and never echoes raw secrets in errors.
//! Downstream library-embedder OAuth credential artifact import codecs.
//!
//! Used by Vault ingestion facades (`awaken-cloud` / `awaken-flow`) to decode
//! user-submitted CLI OAuth files into [`OAuthCredentialMaterial`] without ever
//! echoing raw secret values in diagnostics.

use awaken_acp_contract::managed_credential::CredentialArtifactCodec;
use awaken_agent_contract::RedactedString;
use awaken_credential_contract::OAuthCredentialMaterial;

/// Value-free parse error for imported OAuth credential artifacts.
///
/// Diagnostics report only structural error class and field paths, never raw
/// JSON fragments or secret values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ArtifactDecodeError {
    #[error("credential artifact payload is empty")]
    EmptyPayload,
    #[error("credential artifact payload is not valid JSON")]
    InvalidJson,
    #[error("credential artifact missing required field `{0}`")]
    MissingField(&'static str),
    #[error("credential artifact field `{0}` must be a non-empty string")]
    EmptyField(&'static str),
    #[error("credential artifact field `{0}` has an unexpected type")]
    WrongFieldType(&'static str),
}

/// Decode a user-supplied OAuth credential artifact (or bare refresh token for
/// codecs that admit one) into [`OAuthCredentialMaterial`] using an explicit
/// field allowlist. Extra upstream fields are ignored; raw secret material is
/// never echoed in any error.
pub fn decode_oauth_artifact(
    codec: CredentialArtifactCodec,
    raw_input: &str,
) -> Result<OAuthCredentialMaterial, ArtifactDecodeError> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err(ArtifactDecodeError::EmptyPayload);
    }
    match codec {
        CredentialArtifactCodec::CodexAuthJson => decode_codex_oauth_json(trimmed),
        CredentialArtifactCodec::AgyOAuthJson => {
            if !trimmed.starts_with('{')
                && !trimmed.starts_with('[')
                && !trimmed.contains(char::is_whitespace)
            {
                return Ok(OAuthCredentialMaterial {
                    access_token: RedactedString::new(String::new()),
                    refresh_token: RedactedString::new(trimmed.to_owned()),
                    // Epoch 0 forces `agy` to refresh immediately on first use.
                    expires_at_unix_ms: Some(0),
                    account_id: None,
                    account_plan: None,
                });
            }
            decode_agy_oauth_json(trimmed)
        }
    }
}

fn decode_codex_oauth_json(raw_json: &str) -> Result<OAuthCredentialMaterial, ArtifactDecodeError> {
    let root: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|_| ArtifactDecodeError::InvalidJson)?;
    let tokens = root
        .get("tokens")
        .ok_or(ArtifactDecodeError::MissingField("tokens"))?
        .as_object()
        .ok_or(ArtifactDecodeError::WrongFieldType("tokens"))?;
    let refresh_token = required_non_empty_string(tokens, "refresh_token", "tokens.refresh_token")?;
    let access_token =
        optional_string(tokens, "access_token", "tokens.access_token")?.unwrap_or_default();
    let account_id = optional_string(tokens, "account_id", "tokens.account_id")?
        .filter(|value| !value.trim().is_empty());
    Ok(OAuthCredentialMaterial {
        access_token: RedactedString::new(access_token),
        refresh_token: RedactedString::new(refresh_token),
        expires_at_unix_ms: None,
        account_id,
        account_plan: None,
    })
}

fn decode_agy_oauth_json(raw_json: &str) -> Result<OAuthCredentialMaterial, ArtifactDecodeError> {
    let root: serde_json::Value =
        serde_json::from_str(raw_json).map_err(|_| ArtifactDecodeError::InvalidJson)?;
    let root_obj = root.as_object().ok_or(ArtifactDecodeError::InvalidJson)?;
    let token_obj = root_obj
        .get("token")
        .ok_or(ArtifactDecodeError::MissingField("token"))?
        .as_object()
        .ok_or(ArtifactDecodeError::WrongFieldType("token"))?;
    let refresh_token =
        required_non_empty_string(token_obj, "refresh_token", "token.refresh_token")?;
    let access_token =
        optional_string(token_obj, "access_token", "token.access_token")?.unwrap_or_default();
    let account_id = optional_string(root_obj, "id_token_email", "id_token_email")?
        .filter(|value| !value.trim().is_empty());
    let expires_at_unix_ms = if access_token.is_empty() {
        Some(0)
    } else {
        None
    };
    Ok(OAuthCredentialMaterial {
        access_token: RedactedString::new(access_token),
        refresh_token: RedactedString::new(refresh_token),
        expires_at_unix_ms,
        account_id,
        account_plan: None,
    })
}

fn required_non_empty_string(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &'static str,
) -> Result<String, ArtifactDecodeError> {
    let value = map
        .get(key)
        .ok_or(ArtifactDecodeError::MissingField(path))?;
    let text = value
        .as_str()
        .ok_or(ArtifactDecodeError::WrongFieldType(path))?;
    if text.trim().is_empty() {
        return Err(ArtifactDecodeError::EmptyField(path));
    }
    Ok(text.to_owned())
}

fn optional_string(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &'static str,
) -> Result<Option<String>, ArtifactDecodeError> {
    match map.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ArtifactDecodeError::WrongFieldType(path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_artifact_decoder_is_allowlisted_tolerant_and_value_free() {
        // D1: full AGY JSON with unknown future fields succeeds and drops extras.
        let sample_at = ["fixture", "at"].join("-");
        let sample_rt = ["fixture", "rt"].join("-");
        let agy_raw = serde_json::json!({
            "token": {
                "access_token": sample_at,
                "token_type": "Bearer",
                "refresh_token": sample_rt,
                "expiry": "2026-12-06T22:25:57+08:00",
                "future_field": "ignored",
            },
            "auth_method": "oauth",
            "id_token_email": "dev@example.com",
            "quota_tier": "pro",
        })
        .to_string();
        let decoded = decode_oauth_artifact(CredentialArtifactCodec::AgyOAuthJson, &agy_raw)
            .expect("D1 valid AGY JSON");
        assert_eq!(decoded.access_token.expose_secret(), "fixture-at");
        assert_eq!(decoded.refresh_token.expose_secret(), "fixture-rt");
        assert_eq!(decoded.account_id.as_deref(), Some("dev@example.com"));

        // D2: bare refresh_token string for AGY hydrates epoch-0 expiry to trigger immediate refresh.
        let bare = decode_oauth_artifact(CredentialArtifactCodec::AgyOAuthJson, "fixture-bare-rt")
            .expect("D2 bare AGY refresh_token");
        assert_eq!(bare.refresh_token.expose_secret(), "fixture-bare-rt");
        assert_eq!(bare.access_token.expose_secret(), "");
        assert_eq!(bare.expires_at_unix_ms, Some(0));

        // D3: Codex auth.json round-trips cleanly.
        let codex_raw = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"at","refresh_token":"rt","account_id":"acc-1","extra":true}}"#;
        let codex = decode_oauth_artifact(CredentialArtifactCodec::CodexAuthJson, codex_raw)
            .expect("D3 valid Codex auth.json");
        assert_eq!(codex.refresh_token.expose_secret(), "rt");
        assert_eq!(codex.account_id.as_deref(), Some("acc-1"));

        // D4: errors NEVER echo sensitive values.
        let sentinel = "SUPER_SECRET_SENTINEL_12345";
        let malformed = format!("{{\"token\":{{\"access_token\":\"{sentinel}\"}}}}");
        let err = decode_oauth_artifact(CredentialArtifactCodec::AgyOAuthJson, &malformed)
            .expect_err("D4 missing refresh_token must fail");
        assert_eq!(
            err,
            ArtifactDecodeError::MissingField("token.refresh_token")
        );
        assert!(!err.to_string().contains(sentinel));
        assert!(!format!("{err:?}").contains(sentinel));

        let invalid_json = format!("{{{sentinel}");
        let err = decode_oauth_artifact(CredentialArtifactCodec::CodexAuthJson, &invalid_json)
            .expect_err("D4 invalid json");
        assert_eq!(err, ArtifactDecodeError::InvalidJson);
        assert!(!err.to_string().contains(sentinel));
    }
}
