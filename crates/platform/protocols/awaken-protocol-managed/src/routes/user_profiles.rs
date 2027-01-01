// @formal entrypoint managed_user_profiles.capability_and_field_projection_is_total_exclusive_and_exact
//! Managed User Profiles HTTP adapter over the Control-owned Data Subject application.

use std::collections::BTreeMap;
use std::sync::Arc;

use awaken_data_subject_application::{
    CreateUserProfileCommand, DataSubjectApplication, DataSubjectApplicationError,
    EnrollmentTicket, ExternalAccountStatus, ExternalEntityType, ExternalUserDetails,
    ExternalUserDetailsUpdate, GoogleBucketReference, GoogleCmekControlState,
    GoogleCmekControlUpdate, GoogleManagedDataControlsSnapshot, GoogleStorageControlState,
    GoogleStorageControlUpdate, PolicyAttestationRecord, UpdateGoogleDataControlsCommand,
    UpdateUserProfileCommand, UserProfileFieldUpdate, UserProfileRecord, UserProfileRelationship,
    UserProfileTrustGrant, UserProfileTrustGrantStatus,
};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::common::headers::{ManagedCapability, has_capability};
use crate::routes::ManagedJson;
use crate::types::user_profile::{
    AccessType, AccountStatus, ActionUrlCreateParams, CurrentUserProfile, DeletedUserProfile,
    EligibilityList, EligibilityListFile, EnrollmentUrl, EntityType,
    ExternalUserDetails as WireExternalUserDetails, ExternalUserDetailsParams, GaUserProfile,
    GoogleManagedBucketReference, GoogleManagedCmekControl, GoogleManagedCmekControlParams,
    GoogleManagedCmekRegionStatus, GoogleManagedDataControls,
    GoogleManagedDataControlsUpdateParams, GoogleManagedRetiredBucket, GoogleManagedRetiredKey,
    GoogleManagedStorageBucket, GoogleManagedStorageControl, GoogleManagedStorageControlParams,
    GoogleManagedStorageRegionStatus, LegacyUserProfile, PolicyAttestation,
    PolicyAttestationParams, Relationship, TrustGrant, TrustGrantStatus, UserProfile,
    UserProfileAction, UserProfileActionUrl, UserProfileCore, UserProfileCreateParams,
    UserProfileEnforcementStatus, UserProfilePrograms, UserProfileUpdateParams,
};
use crate::types::{ErrorResponse, PageCursor, PageQuery, paginate};

struct UserProfileHttpState {
    application: Arc<DataSubjectApplication>,
    org: String,
}

/// Mount the User Profiles wire adapter over the one Data Subject application.
pub fn user_profiles_router(application: Arc<DataSubjectApplication>, org: String) -> Router {
    Router::new()
        .route("/v1/user_profiles", post(create_profile).get(list_profiles))
        .route(
            "/v1/user_profiles/eligibility_lists",
            get(list_eligibility_lists),
        )
        .route(
            "/v1/user_profiles/eligibility_lists/{id}",
            get(retrieve_eligibility_list),
        )
        .route(
            "/v1/user_profiles/eligibility_lists/{id}/content",
            get(download_eligibility_list),
        )
        .route(
            "/v1/user_profiles/{id}",
            get(retrieve_profile)
                .post(update_profile)
                .delete(delete_profile),
        )
        .route(
            "/v1/user_profiles/{id}/enrollment_url",
            post(enrollment_url),
        )
        .route(
            "/v1/user_profiles/{id}/action_urls",
            post(create_action_url),
        )
        .route(
            "/v1/user_profiles/{id}/providers/google/data_controls",
            get(retrieve_google_data_controls).post(update_google_data_controls),
        )
        .with_state(Arc::new(UserProfileHttpState { application, org }))
}

type WireError = (StatusCode, Json<ErrorResponse>);

fn error_response(error: DataSubjectApplicationError) -> WireError {
    let (status, kind, message) = match error {
        DataSubjectApplicationError::NotFound => (
            StatusCode::NOT_FOUND,
            "not_found_error",
            "user_profile not found".to_string(),
        ),
        DataSubjectApplicationError::InvalidEnrollment
        | DataSubjectApplicationError::InvalidInput(_) => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            error.to_string(),
        ),
        DataSubjectApplicationError::Conflict => {
            (StatusCode::CONFLICT, "conflict_error", error.to_string())
        }
        DataSubjectApplicationError::WeakEnrollmentKey
        | DataSubjectApplicationError::Erasure(_)
        | DataSubjectApplicationError::Repository(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "api_error",
            error.to_string(),
        ),
    };
    (status, Json(ErrorResponse::new(kind, message)))
}

fn bad_request(message: impl Into<String>) -> WireError {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::new("invalid_request_error", message)),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UserProfileProjection {
    /// `user-profiles-2026-03-24`: legacy `relationship` access model.
    Legacy,
    /// `user-profiles-2026-08-18`: `access_type` + `external_user_onboarded_at`.
    Current,
    /// `user-profiles-2026-09-04`: the current vocabulary plus the
    /// platform-stated `external_user_details`.
    External,
    /// GA (`1.18.0` / `2.18.0`, no `user-profiles-*` beta header): adds
    /// `enforcement_actions`, `enforcement_status`, `policy_attestations`, and
    /// `programs` in place of legacy `trust_grants`.
    Ga,
}

fn user_profile_projection(
    legacy: bool,
    current: bool,
    external: bool,
) -> Option<UserProfileProjection> {
    // The legacy vocabulary (03-24) is exclusive: it names a different access
    // model. The current family (08-18, 09-04) is cumulative: an official
    // client may send its default 08-18 selector beside the 09-04 opt-in on
    // one header, and the newer selector decides the projection. Absence of any
    // user-profiles beta selector selects the GA projection.
    match (legacy, current, external) {
        (false, false, false) => Some(UserProfileProjection::Ga),
        (true, false, false) => Some(UserProfileProjection::Legacy),
        (false, true, false) => Some(UserProfileProjection::Current),
        (false, _, true) => Some(UserProfileProjection::External),
        (true, _, _) => None,
    }
}

fn selected_projection(headers: &HeaderMap) -> Result<UserProfileProjection, WireError> {
    let legacy = has_capability(headers, ManagedCapability::UserProfilesLegacy);
    let current = has_capability(headers, ManagedCapability::UserProfilesCurrent);
    let external = has_capability(headers, ManagedCapability::UserProfilesExternal);
    user_profile_projection(legacy, current, external).ok_or_else(|| {
        bad_request("legacy and current User Profiles beta capabilities cannot be combined")
    })
}

/// The fields a request may carry under each projection. `access_type` is
/// current-or-newer vocabulary; `external_user_details` exists under the
/// external (`09-04`) and GA projections. Legacy carries neither.
fn user_profile_field_set_is_valid(
    projection: UserProfileProjection,
    access_type_is_present: bool,
    external_user_details_is_present: bool,
) -> bool {
    match projection {
        UserProfileProjection::Legacy => {
            !access_type_is_present && !external_user_details_is_present
        }
        UserProfileProjection::Current => !external_user_details_is_present,
        UserProfileProjection::External | UserProfileProjection::Ga => true,
    }
}

fn reject_current_only_field(
    projection: UserProfileProjection,
    access_type_is_present: bool,
    external_user_details_is_present: bool,
) -> Result<(), WireError> {
    if user_profile_field_set_is_valid(
        projection,
        access_type_is_present,
        external_user_details_is_present,
    ) {
        Ok(())
    } else if external_user_details_is_present
        && !matches!(
            projection,
            UserProfileProjection::External | UserProfileProjection::Ga
        )
    {
        Err(bad_request(
            "external_user_details requires the user-profiles-2026-09-04 beta capability or GA",
        ))
    } else {
        Err(bad_request(
            "access_type requires the user-profiles-2026-08-18 beta capability or GA",
        ))
    }
}

fn check_len(field: &str, value: Option<&str>) -> Result<(), WireError> {
    if let Some(value) = value
        && value.len() > 255
    {
        return Err(bad_request(format!(
            "{field} must be at most 255 characters"
        )));
    }
    Ok(())
}

fn parse_external_user_onboarded_at(value: Option<&str>) -> Result<Option<i64>, WireError> {
    value
        .map(|value| {
            chrono::DateTime::parse_from_rfc3339(value)
                .map(|timestamp| timestamp.timestamp_millis())
                .map_err(|_| {
                    bad_request("external_user_onboarded_at must be an RFC 3339 timestamp")
                })
        })
        .transpose()
}

fn external_user_details_to_application(
    params: Option<ExternalUserDetailsParams>,
) -> Result<Option<ExternalUserDetailsUpdate>, WireError> {
    let Some(params) = params else {
        return Ok(None);
    };
    for (field, value) in [
        ("external_user_details.country", &params.country),
        ("external_user_details.email_hash", &params.email_hash),
        ("external_user_details.name_hash", &params.name_hash),
        ("external_user_details.reference_id", &params.reference_id),
    ] {
        check_len(field, value.as_ref().and_then(|value| value.as_deref()))?;
    }
    if let Some(country) = params.country.as_ref().and_then(|value| value.as_deref())
        && !(country.len() == 2 && country.bytes().all(|byte| byte.is_ascii_uppercase()))
    {
        return Err(bad_request(
            "external_user_details.country must be an ISO 3166-1 alpha-2 code",
        ));
    }
    let onboarded_at = params
        .onboarded_at
        .as_deref()
        .map(|value| {
            chrono::DateTime::parse_from_rfc3339(value)
                .map(|timestamp| timestamp.timestamp_millis())
                .map_err(|_| {
                    bad_request("external_user_details.onboarded_at must be an RFC 3339 timestamp")
                })
        })
        .transpose()?;
    Ok(Some(ExternalUserDetailsUpdate {
        account_status: field_update(params.account_status.map(|value| {
            value.map(|status| match status {
                AccountStatus::Active => ExternalAccountStatus::Active,
                AccountStatus::Suspended => ExternalAccountStatus::Suspended,
                AccountStatus::Blocked => ExternalAccountStatus::Blocked,
            })
        })),
        country: field_update(params.country),
        email_hash: field_update(params.email_hash),
        entity_type: field_update(params.entity_type.map(|value| {
            value.map(|kind| match kind {
                EntityType::Individual => ExternalEntityType::Individual,
                EntityType::Business => ExternalEntityType::Business,
                EntityType::NonProfit => ExternalEntityType::NonProfit,
                EntityType::Government => ExternalEntityType::Government,
            })
        })),
        name_hash: field_update(params.name_hash),
        onboarded_at,
        reference_id: field_update(params.reference_id),
    }))
}

fn external_user_details_to_wire(details: ExternalUserDetails) -> WireExternalUserDetails {
    WireExternalUserDetails {
        account_status: details.account_status.map(|status| match status {
            ExternalAccountStatus::Active => AccountStatus::Active,
            ExternalAccountStatus::Suspended => AccountStatus::Suspended,
            ExternalAccountStatus::Blocked => AccountStatus::Blocked,
        }),
        country: details.country,
        email_hash: details.email_hash,
        entity_type: details.entity_type.map(|kind| match kind {
            ExternalEntityType::Individual => EntityType::Individual,
            ExternalEntityType::Business => EntityType::Business,
            ExternalEntityType::NonProfit => EntityType::NonProfit,
            ExternalEntityType::Government => EntityType::Government,
        }),
        name_hash: details.name_hash,
        onboarded_at: details
            .onboarded_at
            .map(|value| awaken_time::utc::epoch_millis_to_rfc3339(value.max(0) as u64)),
        reference_id: details.reference_id,
    }
}

fn relationship_to_application(value: Relationship) -> UserProfileRelationship {
    match value {
        Relationship::External => UserProfileRelationship::External,
        Relationship::Resold => UserProfileRelationship::Resold,
        Relationship::Internal => UserProfileRelationship::Internal,
    }
}

fn relationship_to_wire(value: UserProfileRelationship) -> Relationship {
    match value {
        UserProfileRelationship::External => Relationship::External,
        UserProfileRelationship::Resold => Relationship::Resold,
        UserProfileRelationship::Internal => Relationship::Internal,
    }
}

fn access_type_to_application(
    value: AccessType,
) -> awaken_data_subject_application::UserProfileAccessType {
    match value {
        AccessType::Application => {
            awaken_data_subject_application::UserProfileAccessType::Application
        }
        AccessType::Passthrough => {
            awaken_data_subject_application::UserProfileAccessType::Passthrough
        }
    }
}

fn access_type_to_wire(
    value: awaken_data_subject_application::UserProfileAccessType,
) -> AccessType {
    match value {
        awaken_data_subject_application::UserProfileAccessType::Application => {
            AccessType::Application
        }
        awaken_data_subject_application::UserProfileAccessType::Passthrough => {
            AccessType::Passthrough
        }
    }
}

fn access_type_relationship(value: AccessType) -> Relationship {
    match value {
        AccessType::Application => Relationship::External,
        AccessType::Passthrough => Relationship::Resold,
    }
}

fn validate_access_relationship(
    access_type: AccessType,
    relationship: Relationship,
) -> Result<(), WireError> {
    if access_type_relationship(access_type) == relationship {
        Ok(())
    } else {
        Err(bad_request(
            "access_type and relationship describe different profile access models",
        ))
    }
}

fn grant_to_application(value: TrustGrant) -> UserProfileTrustGrant {
    UserProfileTrustGrant {
        status: match value.status {
            TrustGrantStatus::Active => UserProfileTrustGrantStatus::Active,
            TrustGrantStatus::Pending => UserProfileTrustGrantStatus::Pending,
            TrustGrantStatus::Rejected => UserProfileTrustGrantStatus::Rejected,
        },
    }
}

fn grant_to_wire(value: UserProfileTrustGrant) -> TrustGrant {
    TrustGrant {
        status: match value.status {
            UserProfileTrustGrantStatus::Active => TrustGrantStatus::Active,
            UserProfileTrustGrantStatus::Pending => TrustGrantStatus::Pending,
            UserProfileTrustGrantStatus::Rejected => TrustGrantStatus::Rejected,
        },
    }
}

fn policy_attestation_to_application(
    value: PolicyAttestationParams,
) -> Result<PolicyAttestationRecord, WireError> {
    match value {
        PolicyAttestationParams::List {
            eligibility_list_id,
        } => {
            if eligibility_list_id.trim().is_empty() {
                return Err(bad_request(
                    "policy_attestations eligibility_list_id must be non-empty",
                ));
            }
            Ok(PolicyAttestationRecord::List {
                eligibility_list_id,
            })
        }
        PolicyAttestationParams::Policy {} => Ok(PolicyAttestationRecord::Policy),
    }
}

fn policy_attestation_to_wire(value: PolicyAttestationRecord) -> PolicyAttestation {
    match value {
        PolicyAttestationRecord::List {
            eligibility_list_id,
        } => PolicyAttestation::List {
            eligibility_list_id,
        },
        PolicyAttestationRecord::Policy => PolicyAttestation::Policy {},
        PolicyAttestationRecord::Unspecified => PolicyAttestation::Unspecified {},
    }
}

fn validate_policy_attestations_write(
    headers: &HeaderMap,
    attestations: &Option<BTreeMap<String, Option<PolicyAttestationParams>>>,
) -> Result<(), WireError> {
    let Some(map) = attestations else {
        return Ok(());
    };
    if !has_capability(headers, ManagedCapability::PlatformEfsAttestation) {
        return Err(bad_request(format!(
            "policy_attestations requires the {} beta capability",
            ManagedCapability::PlatformEfsAttestation.beta(),
        )));
    }
    for key in map.keys() {
        if key.trim().is_empty() || key.len() > 128 {
            return Err(bad_request(
                "policy_attestations keys must be 1 to 128 non-empty characters",
            ));
        }
    }
    Ok(())
}

fn project(
    record: UserProfileRecord,
    projection: UserProfileProjection,
    include_attestations: bool,
) -> UserProfile {
    let relationship = relationship_to_wire(record.relationship);
    let access_type = record.access_type.map(access_type_to_wire);
    let created_at = awaken_time::utc::epoch_millis_to_rfc3339(record.created_at.max(0) as u64);
    let updated_at = awaken_time::utc::epoch_millis_to_rfc3339(record.updated_at.max(0) as u64);
    if projection == UserProfileProjection::Ga {
        let resolved_access_type = access_type.unwrap_or(match relationship {
            Relationship::Resold => AccessType::Passthrough,
            Relationship::External | Relationship::Internal => AccessType::Application,
        });
        let policy_attestations = include_attestations.then(|| {
            record
                .policy_attestations
                .into_iter()
                .map(|(key, value)| (key, policy_attestation_to_wire(value)))
                .collect()
        });
        let mut details =
            external_user_details_to_wire(record.external_user_details.unwrap_or_default());
        if details.reference_id.is_none() {
            details.reference_id = record.external_id;
        }
        if details.onboarded_at.is_none() {
            details.onboarded_at = record
                .external_user_onboarded_at
                .map(|value| awaken_time::utc::epoch_millis_to_rfc3339(value.max(0) as u64));
        }
        return UserProfile::Ga(GaUserProfile {
            id: record.id,
            access_type: resolved_access_type,
            created_at,
            enforcement_actions: Vec::new(),
            enforcement_status: UserProfileEnforcementStatus::Unrestricted,
            external_user_details: details,
            metadata: record.metadata,
            name: record.name,
            policy_attestations,
            programs: UserProfilePrograms::default(),
            object_type: "user_profile",
            updated_at,
        });
    }
    let fallback_external_id = record.external_id.or_else(|| {
        record
            .external_user_details
            .as_ref()
            .and_then(|details| details.reference_id.clone())
    });
    let fallback_onboarded_at = record.external_user_onboarded_at.or_else(|| {
        record
            .external_user_details
            .as_ref()
            .and_then(|details| details.onboarded_at)
    });
    let core = UserProfileCore {
        id: record.id,
        created_at,
        updated_at,
        metadata: record.metadata,
        trust_grants: record
            .trust_grants
            .into_iter()
            .map(|(name, grant)| (name, grant_to_wire(grant)))
            .collect(),
        object_type: "user_profile",
        external_id: fallback_external_id,
        name: record.name,
    };
    match projection {
        UserProfileProjection::Legacy => {
            UserProfile::Legacy(LegacyUserProfile { core, relationship })
        }
        UserProfileProjection::Current => UserProfile::Current(CurrentUserProfile {
            core,
            access_type,
            external_user_onboarded_at: fallback_onboarded_at
                .map(|value| awaken_time::utc::epoch_millis_to_rfc3339(value.max(0) as u64)),
            external_user_details: None,
        }),
        UserProfileProjection::External => UserProfile::Current(CurrentUserProfile {
            core,
            access_type,
            external_user_onboarded_at: fallback_onboarded_at
                .map(|value| awaken_time::utc::epoch_millis_to_rfc3339(value.max(0) as u64)),
            // The platform's record is always presented under this selector,
            // every field `null` until stated, so a reader sees one shape.
            external_user_details: Some(external_user_details_to_wire(
                record.external_user_details.unwrap_or_default(),
            )),
        }),
        UserProfileProjection::Ga => unreachable!("handled above"),
    }
}

async fn create_profile(
    State(state): State<Arc<UserProfileHttpState>>,
    headers: HeaderMap,
    ManagedJson(params): ManagedJson<UserProfileCreateParams>,
) -> Result<Json<UserProfile>, WireError> {
    let projection = selected_projection(&headers)?;
    reject_current_only_field(
        projection,
        params.access_type.is_some(),
        params.external_user_details.is_some(),
    )?;
    validate_policy_attestations_write(&headers, &params.policy_attestations)?;
    check_len("external_id", params.external_id.as_deref())?;
    check_len("name", params.name.as_deref())?;
    let external_user_onboarded_at =
        parse_external_user_onboarded_at(params.external_user_onboarded_at.as_deref())?;
    let external_user_details = external_user_details_to_application(params.external_user_details)?;
    let mut policy_attestations = BTreeMap::new();
    if let Some(entries) = params.policy_attestations {
        for (key, value) in entries {
            if let Some(attestation) = value {
                policy_attestations.insert(key, policy_attestation_to_application(attestation)?);
            }
        }
    }
    if let (Some(access_type), Some(relationship)) = (params.access_type, params.relationship) {
        validate_access_relationship(access_type, relationship)?;
    }
    let relationship = params
        .relationship
        .or_else(|| params.access_type.map(access_type_relationship))
        .unwrap_or_default();
    let include_attestations = has_capability(&headers, ManagedCapability::PlatformEfsAttestation);
    state
        .application
        .create_user_profile(CreateUserProfileCommand {
            org: state.org.clone(),
            metadata: params.metadata,
            relationship: relationship_to_application(relationship),
            access_type: params.access_type.map(access_type_to_application),
            external_id: params.external_id,
            external_user_onboarded_at,
            external_user_details,
            name: params.name,
            policy_attestations,
        })
        .await
        .map(|record| project(record, projection, include_attestations))
        .map(Json)
        .map_err(error_response)
}

async fn retrieve_profile(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<UserProfile>, WireError> {
    let projection = selected_projection(&headers)?;
    let include_attestations = has_capability(&headers, ManagedCapability::PlatformEfsAttestation);
    state
        .application
        .get_user_profile(&state.org, &id)
        .await
        .map(|record| project(record, projection, include_attestations))
        .map(Json)
        .map_err(error_response)
}

async fn delete_profile(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<DeletedUserProfile>, WireError> {
    selected_projection(&headers)?;
    state
        .application
        .delete_user_profile(&state.org, &id)
        .await
        .map(|id| {
            Json(DeletedUserProfile {
                user_profile_id: id.clone(),
                id,
                object_type: "user_profile_deleted",
            })
        })
        .map_err(error_response)
}

#[derive(Clone, Copy, Debug, Default)]
enum UserProfileListOrder {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UserProfileListOrderBy {
    #[default]
    CreatedAt,
    Name,
}

impl std::str::FromStr for UserProfileListOrder {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "asc" => Ok(Self::Asc),
            "desc" => Ok(Self::Desc),
            _ => Err("order must be `asc` or `desc`"),
        }
    }
}

impl std::str::FromStr for UserProfileListOrderBy {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "created_at" => Ok(Self::CreatedAt),
            "name" => Ok(Self::Name),
            _ => Err("order_by must be `created_at` or `name`"),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct UserProfileListParams {
    page: PageQuery,
    order: Option<UserProfileListOrder>,
    order_by: Option<UserProfileListOrderBy>,
    enforcement_status: Vec<UserProfileEnforcementStatus>,
}

pub(crate) fn parse_user_profile_list_params(
    raw: Option<&str>,
) -> Result<UserProfileListParams, WireError> {
    let mut params = UserProfileListParams::default();
    for (key, value) in raw
        .into_iter()
        .flat_map(|query| form_urlencoded::parse(query.as_bytes()))
    {
        match key.as_ref() {
            "beta" => {}
            "limit" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    params.page.limit = Some(
                        non_empty
                            .parse::<usize>()
                            .map_err(|_| bad_request("limit must be an unsigned integer"))?,
                    );
                }
            }
            "page" => {
                params.page.page =
                    crate::types::page::non_empty_query_value(&value).map(str::to_owned);
            }
            "order" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    params.order = Some(non_empty.parse().map_err(bad_request)?);
                }
            }
            "order_by" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    params.order_by = Some(non_empty.parse().map_err(bad_request)?);
                }
            }
            "enforcement_status" | "enforcement_status[]" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    params
                        .enforcement_status
                        .push(non_empty.parse().map_err(bad_request)?);
                }
            }
            unknown => {
                return Err(bad_request(format!(
                    "unknown user_profiles list parameter `{unknown}`"
                )));
            }
        }
    }
    Ok(params)
}

async fn list_profiles(
    State(state): State<Arc<UserProfileHttpState>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<PageCursor<UserProfile>>, WireError> {
    let projection = selected_projection(&headers)?;
    let query = parse_user_profile_list_params(raw.as_deref())?;
    if !query.enforcement_status.is_empty() && projection != UserProfileProjection::Ga {
        return Err(bad_request(
            "enforcement_status is not supported under user-profiles-2026-09-04 and earlier beta headers",
        ));
    }
    let include_attestations = has_capability(&headers, ManagedCapability::PlatformEfsAttestation);
    let mut data = state
        .application
        .list_user_profiles(&state.org)
        .await
        .map_err(error_response)?;
    if !query.enforcement_status.is_empty()
        && !query
            .enforcement_status
            .contains(&UserProfileEnforcementStatus::Unrestricted)
    {
        data.clear();
    }
    if matches!(query.order_by, Some(UserProfileListOrderBy::Name)) {
        data.sort_by(|left, right| {
            (
                left.name.as_deref().unwrap_or(""),
                left.created_at,
                left.id.as_str(),
            )
                .cmp(&(
                    right.name.as_deref().unwrap_or(""),
                    right.created_at,
                    right.id.as_str(),
                ))
        });
    }
    if matches!(query.order, Some(UserProfileListOrder::Desc)) {
        data.reverse();
    }
    let page = paginate(data, &query.page, |profile| profile.id.as_str());
    Ok(Json(PageCursor {
        data: page
            .data
            .into_iter()
            .map(|record| project(record, projection, include_attestations))
            .collect(),
        next_page: page.next_page,
    }))
}

async fn update_profile(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ManagedJson(params): ManagedJson<UserProfileUpdateParams>,
) -> Result<Json<UserProfile>, WireError> {
    let projection = selected_projection(&headers)?;
    reject_current_only_field(
        projection,
        params.access_type.is_some(),
        params.external_user_details.is_some(),
    )?;
    validate_policy_attestations_write(&headers, &params.policy_attestations)?;
    let external_user_details = external_user_details_to_application(params.external_user_details)?;
    check_len(
        "external_id",
        params
            .external_id
            .as_ref()
            .and_then(|value| value.as_deref()),
    )?;
    let external_user_onboarded_at =
        parse_external_user_onboarded_at(params.external_user_onboarded_at.as_deref())?;
    check_len(
        "name",
        params.name.as_ref().and_then(|value| value.as_deref()),
    )?;
    let trust_grants = params.trust_grants.map(|grants| {
        grants
            .into_iter()
            .map(|(name, grant)| (name, grant_to_application(grant)))
            .collect::<BTreeMap<_, _>>()
    });
    let policy_attestations = params
        .policy_attestations
        .map(|entries| {
            entries
                .into_iter()
                .map(|(key, value)| {
                    value
                        .map(policy_attestation_to_application)
                        .transpose()
                        .map(|converted| (key, converted))
                })
                .collect::<Result<BTreeMap<_, _>, _>>()
        })
        .transpose()?;
    if let (Some(Some(access_type)), Some(relationship)) = (params.access_type, params.relationship)
    {
        validate_access_relationship(access_type, relationship.unwrap_or_default())?;
    }
    let (access_type, relationship) = match (params.access_type, params.relationship) {
        (Some(Some(access_type)), None) => (
            Some(Some(access_type_to_application(access_type))),
            Some(relationship_to_application(access_type_relationship(
                access_type,
            ))),
        ),
        (Some(access_type), relationship) => (
            Some(access_type.map(access_type_to_application)),
            relationship.map(|value| relationship_to_application(value.unwrap_or_default())),
        ),
        (None, Some(relationship)) => (
            Some(None),
            Some(relationship_to_application(
                relationship.unwrap_or_default(),
            )),
        ),
        (None, None) => (None, None),
    };
    let include_attestations = has_capability(&headers, ManagedCapability::PlatformEfsAttestation);
    state
        .application
        .update_user_profile(
            &state.org,
            &id,
            UpdateUserProfileCommand {
                metadata: params.metadata,
                relationship,
                access_type,
                trust_grants,
                external_id: field_update(params.external_id),
                external_user_onboarded_at,
                external_user_details,
                name: field_update(params.name),
                policy_attestations,
            },
        )
        .await
        .map(|record| project(record, projection, include_attestations))
        .map(Json)
        .map_err(error_response)
}

fn field_update<T>(value: Option<Option<T>>) -> Option<UserProfileFieldUpdate<T>> {
    value.map(|value| match value {
        Some(value) => UserProfileFieldUpdate::Replace(value),
        None => UserProfileFieldUpdate::Clear,
    })
}

async fn enrollment_url(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<EnrollmentUrl>, WireError> {
    selected_projection(&headers)?;
    state
        .application
        .mint_enrollment(&state.org, &id)
        .await
        .map(|EnrollmentTicket { url, expires_at }| {
            Json(EnrollmentUrl {
                object_type: "enrollment_url",
                url,
                expires_at: awaken_time::utc::epoch_millis_to_rfc3339(expires_at.max(0) as u64),
            })
        })
        .map_err(error_response)
}

async fn create_action_url(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ManagedJson(params): ManagedJson<ActionUrlCreateParams>,
) -> Result<Json<UserProfileActionUrl>, WireError> {
    selected_projection(&headers)?;
    let UserProfileAction::EnrollEndUser {} = params.action;
    state
        .application
        .mint_enrollment(&state.org, &id)
        .await
        .map(|EnrollmentTicket { url, expires_at }| {
            Json(UserProfileActionUrl {
                expires_at: awaken_time::utc::epoch_millis_to_rfc3339(expires_at.max(0) as u64),
                object_type: "user_profile_action_url",
                url,
            })
        })
        .map_err(error_response)
}

// -- Eligibility lists (`platform-efs-attestation-2026-11-05`) --

const BUILTIN_EFS_ELIGIBILITY_LIST_ID: &str = "elst_011AwakenEfsEdc20261119v1";
const BUILTIN_EFS_ELIGIBILITY_POLICY: &str = "efs_edc_20261119";
const BUILTIN_EFS_ELIGIBILITY_POLICY_DATE: &str = "2026-11-19T00:00:00Z";
const BUILTIN_EFS_ELIGIBILITY_CONTENT: &[u8] =
    b"{\"policy\":\"efs_edc_20261119\",\"version\":1,\"organizations\":[]}\n";

fn builtin_eligibility_list() -> EligibilityList {
    let digest = Sha256::digest(BUILTIN_EFS_ELIGIBILITY_CONTENT);
    let sha256: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    EligibilityList {
        id: BUILTIN_EFS_ELIGIBILITY_LIST_ID.to_string(),
        created_at: BUILTIN_EFS_ELIGIBILITY_POLICY_DATE.to_string(),
        file: EligibilityListFile {
            sha256,
            size_bytes: BUILTIN_EFS_ELIGIBILITY_CONTENT.len() as u64,
        },
        policy: BUILTIN_EFS_ELIGIBILITY_POLICY.to_string(),
        object_type: "eligibility_list",
    }
}

fn require_efs_attestation_beta(headers: &HeaderMap) -> Result<(), WireError> {
    if has_capability(headers, ManagedCapability::PlatformEfsAttestation) {
        Ok(())
    } else {
        Err(bad_request(format!(
            "the {} beta is required: send the `anthropic-beta: {}` header",
            ManagedCapability::PlatformEfsAttestation.beta(),
            ManagedCapability::PlatformEfsAttestation.beta(),
        )))
    }
}

fn eligibility_list_not_found(id: &str) -> WireError {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse::new(
            "not_found_error",
            format!("eligibility_list_not_found: eligibility list `{id}` not found"),
        )),
    )
}

#[derive(Debug, Default)]
pub(crate) struct EligibilityListListParams {
    policy: String,
    page: PageQuery,
}

pub(crate) fn parse_eligibility_list_params(
    raw: Option<&str>,
) -> Result<EligibilityListListParams, WireError> {
    let mut policy: Option<String> = None;
    let mut page = PageQuery::default();
    for (key, value) in raw
        .into_iter()
        .flat_map(|query| form_urlencoded::parse(query.as_bytes()))
    {
        match key.as_ref() {
            "beta" => {}
            "policy" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    policy = Some(non_empty.to_owned());
                }
            }
            "limit" => {
                if let Some(non_empty) = crate::types::page::non_empty_query_value(&value) {
                    page.limit = Some(
                        non_empty
                            .parse::<usize>()
                            .map_err(|_| bad_request("limit must be an unsigned integer"))?,
                    );
                }
            }
            "page" => {
                page.page = crate::types::page::non_empty_query_value(&value).map(str::to_owned);
            }
            unknown => {
                return Err(bad_request(format!(
                    "unknown eligibility_lists list parameter `{unknown}`"
                )));
            }
        }
    }
    let Some(policy) = policy else {
        return Err(bad_request("policy query parameter is required"));
    };
    Ok(EligibilityListListParams { policy, page })
}

async fn list_eligibility_lists(
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<PageCursor<EligibilityList>>, WireError> {
    require_efs_attestation_beta(&headers)?;
    let query = parse_eligibility_list_params(raw.as_deref())?;
    let items = if query.policy == BUILTIN_EFS_ELIGIBILITY_POLICY {
        vec![builtin_eligibility_list()]
    } else {
        Vec::new()
    };
    let page = paginate(items, &query.page, |item| item.id.as_str());
    Ok(Json(page))
}

async fn retrieve_eligibility_list(
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<EligibilityList>, WireError> {
    require_efs_attestation_beta(&headers)?;
    if id == BUILTIN_EFS_ELIGIBILITY_LIST_ID {
        Ok(Json(builtin_eligibility_list()))
    } else {
        Err(eligibility_list_not_found(&id))
    }
}

async fn download_eligibility_list(
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<axum::response::Response, WireError> {
    require_efs_attestation_beta(&headers)?;
    if id == BUILTIN_EFS_ELIGIBILITY_LIST_ID {
        let mut response = (StatusCode::OK, BUILTIN_EFS_ELIGIBILITY_CONTENT).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        Ok(response)
    } else {
        Err(eligibility_list_not_found(&id))
    }
}

// -- Google-managed data controls (`google-managed-data-controls-2026-09-01`) --

fn require_google_data_controls_beta(headers: &HeaderMap) -> Result<(), WireError> {
    if has_capability(headers, ManagedCapability::GoogleManagedDataControls) {
        Ok(())
    } else {
        Err(bad_request(format!(
            "the {} beta is required: send the `anthropic-beta: {}` header",
            ManagedCapability::GoogleManagedDataControls.beta(),
            ManagedCapability::GoogleManagedDataControls.beta(),
        )))
    }
}

fn project_google_data_controls(
    snapshot: GoogleManagedDataControlsSnapshot,
) -> GoogleManagedDataControls {
    let cmek = match snapshot.record.cmek {
        GoogleCmekControlState::Disabled { retired_keys } => GoogleManagedCmekControl::Disabled {
            retired_keys: retired_keys
                .into_iter()
                .map(|entry| GoogleManagedRetiredKey {
                    expires_at: awaken_time::utc::epoch_millis_to_rfc3339(
                        entry.expires_at.max(0) as u64
                    ),
                    external_key_id: entry.external_key_id,
                    region: entry.region,
                })
                .collect(),
        },
        GoogleCmekControlState::Enabled {
            external_key_ids,
            retired_keys,
            validated_at,
        } => {
            let status = external_key_ids
                .iter()
                .map(|(region, key_id)| {
                    let at = validated_at
                        .get(region)
                        .copied()
                        .unwrap_or(snapshot.record.updated_at);
                    let at_rfc = awaken_time::utc::epoch_millis_to_rfc3339(at.max(0) as u64);
                    (
                        region.clone(),
                        GoogleManagedCmekRegionStatus::Active {
                            effective_external_key_id: Some(key_id.clone()),
                            error: None,
                            last_checked_at: Some(at_rfc.clone()),
                            validated_at: at_rfc,
                        },
                    )
                })
                .collect();
            GoogleManagedCmekControl::Enabled {
                external_key_ids,
                retired_keys: retired_keys
                    .into_iter()
                    .map(|entry| GoogleManagedRetiredKey {
                        expires_at: awaken_time::utc::epoch_millis_to_rfc3339(
                            entry.expires_at.max(0) as u64,
                        ),
                        external_key_id: entry.external_key_id,
                        region: entry.region,
                    })
                    .collect(),
                status,
            }
        }
    };
    let storage = match snapshot.record.storage {
        GoogleStorageControlState::Disabled { retired_buckets } => {
            GoogleManagedStorageControl::Disabled {
                retired_buckets: retired_buckets
                    .into_iter()
                    .map(|entry| GoogleManagedRetiredBucket {
                        bucket_name: entry.bucket_name,
                        expires_at: awaken_time::utc::epoch_millis_to_rfc3339(
                            entry.expires_at.max(0) as u64,
                        ),
                        project_number: entry.project_number,
                        region: entry.region,
                    })
                    .collect(),
            }
        }
        GoogleStorageControlState::Enabled {
            buckets,
            retired_buckets,
            validated_at,
        } => {
            let wire_buckets = buckets
                .iter()
                .map(|(region, bucket)| {
                    (
                        region.clone(),
                        GoogleManagedStorageBucket {
                            bucket_name: bucket.bucket_name.clone(),
                            kms_key_name: None,
                            location: Some(region.to_uppercase()),
                            project_id: None,
                            project_number: bucket.project_number.clone(),
                        },
                    )
                })
                .collect();
            let status = buckets
                .into_iter()
                .map(|(region, bucket)| {
                    let at = validated_at
                        .get(&region)
                        .copied()
                        .unwrap_or(snapshot.record.updated_at);
                    (
                        region,
                        GoogleManagedStorageRegionStatus::Active {
                            effective_bucket: Some(GoogleManagedBucketReference {
                                bucket_name: bucket.bucket_name,
                                project_number: bucket.project_number,
                            }),
                            failed_checks: Vec::new(),
                            validated_at: awaken_time::utc::epoch_millis_to_rfc3339(
                                at.max(0) as u64
                            ),
                        },
                    )
                })
                .collect();
            GoogleManagedStorageControl::Enabled {
                buckets: wire_buckets,
                retired_buckets: retired_buckets
                    .into_iter()
                    .map(|entry| GoogleManagedRetiredBucket {
                        bucket_name: entry.bucket_name,
                        expires_at: awaken_time::utc::epoch_millis_to_rfc3339(
                            entry.expires_at.max(0) as u64,
                        ),
                        project_number: entry.project_number,
                        region: entry.region,
                    })
                    .collect(),
                status,
            }
        }
    };
    GoogleManagedDataControls {
        bucket_label_value: snapshot.bucket_label_value,
        cmek,
        storage,
        object_type: "google_managed_data_controls",
        updated_at: awaken_time::utc::epoch_millis_to_rfc3339(
            snapshot.record.updated_at.max(0) as u64
        ),
        user_profile_id: snapshot.user_profile_id,
    }
}

async fn retrieve_google_data_controls(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<GoogleManagedDataControls>, WireError> {
    require_google_data_controls_beta(&headers)?;
    selected_projection(&headers)?;
    state
        .application
        .get_google_data_controls(&state.org, &id)
        .await
        .map(project_google_data_controls)
        .map(Json)
        .map_err(error_response)
}

async fn update_google_data_controls(
    State(state): State<Arc<UserProfileHttpState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    ManagedJson(params): ManagedJson<GoogleManagedDataControlsUpdateParams>,
) -> Result<Json<GoogleManagedDataControls>, WireError> {
    require_google_data_controls_beta(&headers)?;
    selected_projection(&headers)?;
    let command = UpdateGoogleDataControlsCommand {
        cmek: params.cmek.map(|cmek| match cmek {
            GoogleManagedCmekControlParams::Disabled {} => GoogleCmekControlUpdate::Disabled,
            GoogleManagedCmekControlParams::Enabled { external_key_ids } => {
                GoogleCmekControlUpdate::Enabled { external_key_ids }
            }
        }),
        storage: params.storage.map(|storage| match storage {
            GoogleManagedStorageControlParams::Disabled {} => GoogleStorageControlUpdate::Disabled,
            GoogleManagedStorageControlParams::Enabled { buckets } => {
                GoogleStorageControlUpdate::Enabled {
                    buckets: buckets.map(|entries| {
                        entries
                            .into_iter()
                            .map(|(region, bucket)| {
                                (
                                    region,
                                    bucket.map(|b| GoogleBucketReference {
                                        bucket_name: b.bucket_name,
                                        project_number: b.project_number,
                                    }),
                                )
                            })
                            .collect()
                    }),
                }
            }
        }),
    };
    state
        .application
        .update_google_data_controls(&state.org, &id, command)
        .await
        .map(project_google_data_controls)
        .map(Json)
        .map_err(error_response)
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) x bool(2) x bool(2) x bool(2) = 32
    /// @obligation managed_user_profiles.capability_and_field_projection_is_total_exclusive_and_exact
    #[test]
    fn user_profile_capability_and_field_projection_is_total_exclusive_and_exact() {
        // Legacy (03-24) is exclusive; the current family (08-18, 09-04) is
        // cumulative with the newest selector deciding; absence of any
        // user-profiles beta selector selects GA. The field set admitted by
        // each projection is monotone in the selector's age: legacy admits
        // neither newer field, current admits access_type, external and GA
        // admit both.
        for legacy in [false, true] {
            for current in [false, true] {
                for external in [false, true] {
                    for access_type_is_present in [false, true] {
                        for external_user_details_is_present in [false, true] {
                            let projection = user_profile_projection(legacy, current, external);
                            assert_eq!(projection.is_some(), !legacy || (!current && !external),);
                            match projection {
                                None => {
                                    assert!(legacy && (current || external));
                                }
                                Some(UserProfileProjection::Ga) => {
                                    assert!(!legacy && !current && !external);
                                    assert!(user_profile_field_set_is_valid(
                                        UserProfileProjection::Ga,
                                        access_type_is_present,
                                        external_user_details_is_present,
                                    ));
                                }
                                Some(UserProfileProjection::Legacy) => {
                                    assert!(legacy && !current && !external);
                                    assert_eq!(
                                        user_profile_field_set_is_valid(
                                            UserProfileProjection::Legacy,
                                            access_type_is_present,
                                            external_user_details_is_present,
                                        ),
                                        !access_type_is_present
                                            && !external_user_details_is_present,
                                    );
                                }
                                Some(UserProfileProjection::Current) => {
                                    assert!(current && !legacy && !external);
                                    assert_eq!(
                                        user_profile_field_set_is_valid(
                                            UserProfileProjection::Current,
                                            access_type_is_present,
                                            external_user_details_is_present,
                                        ),
                                        !external_user_details_is_present,
                                    );
                                }
                                Some(UserProfileProjection::External) => {
                                    assert!(external && !legacy);
                                    assert!(user_profile_field_set_is_valid(
                                        UserProfileProjection::External,
                                        access_type_is_present,
                                        external_user_details_is_present,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
