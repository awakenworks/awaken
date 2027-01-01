// @formal surface exclude=wire_dto
// @formal owner crates/platform/protocols/awaken-protocol-managed/src/routes/user_profiles.rs
// @formal reason: Pure serde request and response shapes for the external user-profile API; storage,
// @formal reason: authorization, and update semantics live in the route owner.
//! Wire types for the `user-profiles` resource (`beta.userProfiles.*`): a user
//! profile is the entity behind an agent run (an end user, a resold company, or
//! the platform itself). Pure serde shapes — the store, routes, and record→wire
//! projection live in `routes::user_profiles`.
//!
//! **This is a SEPARATE beta** from the rest of this crate: the official SDK
//! gates `beta.userProfiles.*` behind its own version: SDK 0.117.1 emits
//! `user-profiles-2026-03-24`, while SDK 0.120.0 and the current oracle emit
//! `user-profiles-2026-08-18`, and SDK 0.125.0 / Python 1.5.0 add
//! `user-profiles-2026-09-04`, under which the platform states
//! `external_user_details` about the entity. Neither uses the `managed-agents-2026-04-01`
//! header. `trust_grants` is the end-user's OAuth-style authorization grants —
//! a closed `{ status }` shape — and is deliberately NOT reused for GDPR
//! consent (ADR-0050 keeps consent on the neutral `DataSubject` aggregate).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// How the entity behind a profile relates to the API-key owner.
///
/// SDK: none — the `user-profiles-2026-03-24` `relationship` field, which SDK 0.125.0 no longer declares; served only under that beta header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum Relationship {
    #[default]
    External,
    Resold,
    Internal,
}

/// SDK: inline — `BetaUserProfile.access_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessType {
    Application,
    Passthrough,
}

/// Fields shared by every official `BetaUserProfile` projection.
///
/// The beta capability owns only the access-model vocabulary. Keeping the
/// stable fields in one type prevents the legacy/current serializers from
/// becoming parallel copies of the resource contract.
#[derive(Debug, Clone, Serialize)]
pub struct UserProfileCore {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub metadata: BTreeMap<String, String>,
    /// Trust grants keyed by grant name; empty on this single-machine surface.
    pub trust_grants: BTreeMap<String, TrustGrant>,
    #[serde(rename = "type")]
    pub object_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `BetaUserProfile` selected by `user-profiles-2026-03-24`.
#[derive(Debug, Clone, Serialize)]
pub struct LegacyUserProfile {
    #[serde(flatten)]
    pub core: UserProfileCore,
    pub relationship: Relationship,
}

/// `BetaUserProfile` selected by `user-profiles-2026-08-18`.
#[derive(Debug, Clone, Serialize)]
pub struct CurrentUserProfile {
    #[serde(flatten)]
    pub core: UserProfileCore,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_type: Option<AccessType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_user_onboarded_at: Option<String>,
    /// Present only under `user-profiles-2026-09-04`; every field is `null`
    /// until the platform supplies it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_user_details: Option<ExternalUserDetails>,
}

/// The platform's own statement about the entity behind a profile
/// (`BetaUserProfileExternalUserDetails`). Anthropic does not verify it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExternalUserDetails {
    pub account_status: Option<AccountStatus>,
    pub country: Option<String>,
    pub email_hash: Option<String>,
    pub entity_type: Option<EntityType>,
    pub name_hash: Option<String>,
    pub onboarded_at: Option<String>,
    pub reference_id: Option<String>,
}

/// SDK: inline — `BetaUserProfileExternalUserDetails.account_status`, which the SDK
/// declares as an anonymous string union rather than a named type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Active,
    Suspended,
    Blocked,
}

/// SDK: inline — `BetaUserProfileExternalUserDetails.entity_type`, which the SDK
/// declares as an anonymous string union rather than a named type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityType {
    Individual,
    Business,
    NonProfit,
    Government,
}

/// `BetaUserProfileExternalUserDetailsParams`: every field is optional and
/// nullable, so each one distinguishes absent (keep), `null` (clear), and a
/// value (replace).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalUserDetailsParams {
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub account_status: Option<Option<AccountStatus>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub country: Option<Option<String>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub email_hash: Option<Option<String>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub entity_type: Option<Option<EntityType>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub name_hash: Option<Option<String>>,
    #[serde(default)]
    pub onboarded_at: Option<String>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub reference_id: Option<Option<String>>,
}

/// `UserProfile` / `BetaUserProfile` selected when no `user-profiles-*` beta
/// header is sent (GA in SDK 1.18.0 / Python 2.18.0).
#[derive(Debug, Clone, Serialize)]
pub struct GaUserProfile {
    pub id: String,
    pub access_type: AccessType,
    pub created_at: String,
    pub enforcement_actions: Vec<serde_json::Value>,
    pub enforcement_status: UserProfileEnforcementStatus,
    pub external_user_details: ExternalUserDetails,
    pub metadata: BTreeMap<String, String>,
    pub name: Option<String>,
    /// Present only when the `platform-efs-attestation-2026-11-05` beta header
    /// is sent (`BetaUserProfile`); omitted on pure GA `UserProfile` responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_attestations: Option<BTreeMap<String, PolicyAttestation>>,
    pub programs: UserProfilePrograms,
    #[serde(rename = "type")]
    pub object_type: &'static str,
    pub updated_at: String,
}

/// `BetaUserProfileEnforcementStatus` / `UserProfileEnforcementStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserProfileEnforcementStatus {
    Unrestricted,
    Pending,
    Restricted,
    Banned,
}

impl std::str::FromStr for UserProfileEnforcementStatus {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "unrestricted" => Ok(Self::Unrestricted),
            "pending" => Ok(Self::Pending),
            "restricted" => Ok(Self::Restricted),
            "banned" => Ok(Self::Banned),
            _ => Err(
                "enforcement_status must be `unrestricted`, `pending`, `restricted`, or `banned`",
            ),
        }
    }
}

/// `BetaUserProfilePrograms` / `UserProfilePrograms`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UserProfilePrograms {
    pub cyber: Option<serde_json::Value>,
    pub efs: Option<serde_json::Value>,
}

/// `BetaUserProfilePolicyAttestation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PolicyAttestation {
    List { eligibility_list_id: String },
    Policy {},
    Unspecified {},
}

/// `BetaUserProfilePolicyAttestationParams`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PolicyAttestationParams {
    List { eligibility_list_id: String },
    Policy {},
}

/// `BetaUserProfile` / `UserProfile`.
///
/// The response is selected solely by the explicit beta capability carried on
/// the request (or GA when no `user-profiles-*` beta header is sent). The enum
/// is untagged because all three variants are official wire shapes, not an
/// Awaken-owned discriminator.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum UserProfile {
    Legacy(LegacyUserProfile),
    Current(CurrentUserProfile),
    Ga(GaUserProfile),
}

/// SDK: inline — `BetaUserProfile` (legacy `trust_grants` entry retained for pre-1.18.0 SDK compatibility).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TrustGrant {
    pub status: TrustGrantStatus,
}

/// SDK: inline — `BetaUserProfile` (legacy `trust_grants.*.status` retained for pre-1.18.0 SDK compatibility).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TrustGrantStatus {
    Active,
    Pending,
    Rejected,
}

/// `UserProfileCreateParams`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserProfileCreateParams {
    #[serde(default, deserialize_with = "super::presence::optional_non_null")]
    pub access_type: Option<AccessType>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub external_user_onboarded_at: Option<String>,
    #[serde(default)]
    pub external_user_details: Option<ExternalUserDetailsParams>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub policy_attestations: Option<BTreeMap<String, Option<PolicyAttestationParams>>>,
    #[serde(default, deserialize_with = "super::presence::optional_non_null")]
    pub relationship: Option<Relationship>,
}

/// `BetaDeletedUserProfile` / `DeletedUserProfile`.
#[derive(Debug, Clone, Serialize)]
pub struct DeletedUserProfile {
    pub id: String,
    pub user_profile_id: String,
    #[serde(rename = "type")]
    pub object_type: &'static str,
}

/// `BetaUserProfileEnrollEndUserAction` / `UserProfileEnrollEndUserAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UserProfileAction {
    EnrollEndUser {},
}

/// `ActionURLCreateParams`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionUrlCreateParams {
    pub action: UserProfileAction,
}

/// `BetaUserProfileActionURL` / `UserProfileActionURL`.
#[derive(Debug, Clone, Serialize)]
pub struct UserProfileActionUrl {
    pub expires_at: String,
    #[serde(rename = "type")]
    pub object_type: &'static str,
    pub url: String,
}

/// `BetaEligibilityListFile`.
#[derive(Debug, Clone, Serialize)]
pub struct EligibilityListFile {
    pub sha256: String,
    pub size_bytes: u64,
}

/// `BetaEligibilityList`.
#[derive(Debug, Clone, Serialize)]
pub struct EligibilityList {
    pub id: String,
    pub created_at: String,
    pub file: EligibilityListFile,
    pub policy: String,
    #[serde(rename = "type")]
    pub object_type: &'static str,
}

/// `BetaGoogleManagedBucketReference`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleManagedBucketReference {
    pub bucket_name: String,
    pub project_number: String,
}

/// `BetaGoogleManagedRetiredKey`.
#[derive(Debug, Clone, Serialize)]
pub struct GoogleManagedRetiredKey {
    pub expires_at: String,
    pub external_key_id: String,
    pub region: String,
}

/// `BetaGoogleManagedRetiredBucket`.
#[derive(Debug, Clone, Serialize)]
pub struct GoogleManagedRetiredBucket {
    pub bucket_name: String,
    pub expires_at: String,
    pub project_number: String,
    pub region: String,
}

/// `BetaGoogleManagedCMEKRegionStatus`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleManagedCmekRegionStatus {
    Active {
        effective_external_key_id: Option<String>,
        error: Option<String>,
        last_checked_at: Option<String>,
        validated_at: String,
    },
}

/// `BetaGoogleManagedCMEKControl`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleManagedCmekControl {
    Disabled {
        retired_keys: Vec<GoogleManagedRetiredKey>,
    },
    Enabled {
        external_key_ids: BTreeMap<String, String>,
        retired_keys: Vec<GoogleManagedRetiredKey>,
        status: BTreeMap<String, GoogleManagedCmekRegionStatus>,
    },
}

/// `BetaGoogleManagedStorageBucket`.
#[derive(Debug, Clone, Serialize)]
pub struct GoogleManagedStorageBucket {
    pub bucket_name: String,
    pub kms_key_name: Option<String>,
    pub location: Option<String>,
    pub project_id: Option<String>,
    pub project_number: String,
}

/// `BetaGoogleManagedStorageRegionStatus`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleManagedStorageRegionStatus {
    Active {
        effective_bucket: Option<GoogleManagedBucketReference>,
        failed_checks: Vec<serde_json::Value>,
        validated_at: String,
    },
}

/// `BetaGoogleManagedStorageControl`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleManagedStorageControl {
    Disabled {
        retired_buckets: Vec<GoogleManagedRetiredBucket>,
    },
    Enabled {
        buckets: BTreeMap<String, GoogleManagedStorageBucket>,
        retired_buckets: Vec<GoogleManagedRetiredBucket>,
        status: BTreeMap<String, GoogleManagedStorageRegionStatus>,
    },
}

/// `BetaGoogleManagedDataControls`.
#[derive(Debug, Clone, Serialize)]
pub struct GoogleManagedDataControls {
    pub bucket_label_value: String,
    pub cmek: GoogleManagedCmekControl,
    pub storage: GoogleManagedStorageControl,
    #[serde(rename = "type")]
    pub object_type: &'static str,
    pub updated_at: String,
    pub user_profile_id: String,
}

/// `BetaGoogleManagedCMEKControlParams`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoogleManagedCmekControlParams {
    Disabled {},
    Enabled {
        #[serde(default)]
        external_key_ids: Option<BTreeMap<String, Option<String>>>,
    },
}

/// `BetaGoogleManagedStorageControlParams`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoogleManagedStorageControlParams {
    Disabled {},
    Enabled {
        #[serde(default)]
        buckets: Option<BTreeMap<String, Option<GoogleManagedBucketReference>>>,
    },
}

/// `DataControlUpdateParams`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleManagedDataControlsUpdateParams {
    #[serde(default)]
    pub cmek: Option<GoogleManagedCmekControlParams>,
    #[serde(default)]
    pub storage: Option<GoogleManagedStorageControlParams>,
}

/// `BetaUserProfileEnrollmentURL` — the `POST .../enrollment_url` receipt: a
/// stable per-profile enrollment link with a validity horizon.
#[derive(Debug, Clone, Serialize)]
pub struct EnrollmentUrl {
    #[serde(rename = "type")]
    pub object_type: &'static str,
    pub url: String,
    pub expires_at: String,
}

/// `UserProfileUpdateParams` — a partial update. `external_id` / `name` /
/// `relationship` replace when present; `metadata` is a merge where an **empty
/// string** value removes the key (the SDK's documented convention) and keys not
/// present are preserved.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserProfileUpdateParams {
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub access_type: Option<Option<AccessType>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub external_id: Option<Option<String>>,
    #[serde(default)]
    pub external_user_onboarded_at: Option<String>,
    #[serde(default)]
    pub external_user_details: Option<ExternalUserDetailsParams>,
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub name: Option<Option<String>>,
    #[serde(default)]
    pub policy_attestations: Option<BTreeMap<String, Option<PolicyAttestationParams>>>,
    #[serde(default, deserialize_with = "super::presence::double_option")]
    pub relationship: Option<Option<Relationship>>,
    /// Authorization-style trust grants. These are not GDPR consent grants.
    #[serde(default)]
    pub trust_grants: Option<BTreeMap<String, TrustGrant>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_and_relationship_presence_matches_create_and_update_contracts() {
        // Causes: the fixtures below establish `access and relationship presence` with the concrete
        // inputs, state, dependencies, and failure triggers used by this case.
        // Effects: the observable result `matches create and update contracts` and every asserted
        // state transition or side effect must hold.
        // Constraints/invariants: the Managed edge owns wire validation/projection only;
        // Session/Run stores and committed facts remain the single behavior authority.
        // Decision rule: evaluate every labeled cause partition in this test; each matching rule
        // selects only its stated effect and preserves the authority constraint.
        // Cause/effect graph: create uses optional-but-non-null vocabulary;
        // update uses three-state fields so null can clear legacy/access state.
        //
        // Decision table:
        // | Rule | operation | JSON field | decoded effect |
        // | P1 | create | omitted | None |
        // | P2 | create | null | reject before route/application |
        // | P3 | update | omitted | outer None (preserve) |
        // | P4 | update | null | Some(None) (clear) |
        let created: UserProfileCreateParams =
            serde_json::from_value(serde_json::json!({})).expect("P1 omission");
        assert_eq!(created.access_type, None, "P1");
        assert_eq!(created.relationship, None, "P1");
        assert!(
            serde_json::from_value::<UserProfileCreateParams>(
                serde_json::json!({ "access_type": null })
            )
            .is_err(),
            "P2"
        );
        assert!(
            serde_json::from_value::<UserProfileCreateParams>(
                serde_json::json!({ "relationship": null })
            )
            .is_err(),
            "P2"
        );
        let omitted: UserProfileUpdateParams =
            serde_json::from_value(serde_json::json!({})).expect("P3 omission");
        assert_eq!(omitted.access_type, None, "P3");
        assert_eq!(omitted.relationship, None, "P3");
        let cleared: UserProfileUpdateParams = serde_json::from_value(serde_json::json!({
            "access_type": null,
            "relationship": null,
        }))
        .expect("P4 null");
        assert_eq!(cleared.access_type, Some(None), "P4");
        assert_eq!(cleared.relationship, Some(None), "P4");
    }
}
