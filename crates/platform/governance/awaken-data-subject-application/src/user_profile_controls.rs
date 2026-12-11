// @formal surface exclude=data_subject_control_dto
// @formal reason: Pure value-object state transitions for policy attestations and Google-managed data controls; DataSubject revision monotonicity and erasure safety boundaries live in lib.rs.
// @formal owner crates/platform/governance/awaken-data-subject-application/src/lib.rs
//! Policy attestations and Google-managed data controls owned by the
//! `DataSubject` aggregate (`user-profiles` GA / `platform-efs-attestation` /
//! `google-managed-data-controls`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const RETIREMENT_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Recorded policy attestation on a [`crate::DataSubject`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PolicyAttestationRecord {
    List { eligibility_list_id: String },
    Policy,
    Unspecified,
}

/// Cloud Storage bucket coordinates (`project_number` + `bucket_name`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleBucketReference {
    pub bucket_name: String,
    pub project_number: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleRetiredKey {
    pub expires_at: i64,
    pub external_key_id: String,
    pub region: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleRetiredBucket {
    pub bucket_name: String,
    pub expires_at: i64,
    pub project_number: String,
    pub region: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleCmekControlState {
    Disabled {
        #[serde(default)]
        retired_keys: Vec<GoogleRetiredKey>,
    },
    Enabled {
        #[serde(default)]
        external_key_ids: BTreeMap<String, String>,
        #[serde(default)]
        retired_keys: Vec<GoogleRetiredKey>,
        #[serde(default)]
        validated_at: BTreeMap<String, i64>,
    },
}

impl Default for GoogleCmekControlState {
    fn default() -> Self {
        Self::Disabled {
            retired_keys: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleStorageControlState {
    Disabled {
        #[serde(default)]
        retired_buckets: Vec<GoogleRetiredBucket>,
    },
    Enabled {
        #[serde(default)]
        buckets: BTreeMap<String, GoogleBucketReference>,
        #[serde(default)]
        retired_buckets: Vec<GoogleRetiredBucket>,
        #[serde(default)]
        validated_at: BTreeMap<String, i64>,
    },
}

impl Default for GoogleStorageControlState {
    fn default() -> Self {
        Self::Disabled {
            retired_buckets: Vec::new(),
        }
    }
}

/// Persisted Google-managed data controls for a single user profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleManagedDataControlsRecord {
    #[serde(default)]
    pub cmek: GoogleCmekControlState,
    #[serde(default)]
    pub storage: GoogleStorageControlState,
    pub updated_at: i64,
}

impl GoogleManagedDataControlsRecord {
    #[must_use]
    pub fn initial(at: i64) -> Self {
        Self {
            cmek: GoogleCmekControlState::default(),
            storage: GoogleStorageControlState::default(),
            updated_at: at,
        }
    }
}

/// Snapshot returned to protocol adapters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleManagedDataControlsSnapshot {
    pub user_profile_id: String,
    pub bucket_label_value: String,
    pub record: GoogleManagedDataControlsRecord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleCmekControlUpdate {
    Disabled,
    Enabled {
        external_key_ids: Option<BTreeMap<String, Option<String>>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleStorageControlUpdate {
    Disabled,
    Enabled {
        buckets: Option<BTreeMap<String, Option<GoogleBucketReference>>>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateGoogleDataControlsCommand {
    pub cmek: Option<GoogleCmekControlUpdate>,
    pub storage: Option<GoogleStorageControlUpdate>,
}

/// Deterministic, immutable bucket label value bound to one profile id.
#[must_use]
pub fn stable_bucket_label_value(profile_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"awaken:google-managed-data-controls:bucket-label:v1:");
    digest.update(profile_id.as_bytes());
    let bytes = digest.finalize();
    let hex: String = bytes[..12].iter().map(|b| format!("{b:02x}")).collect();
    format!("uprof-{hex}")
}

/// Apply a partial Google data controls update, returning whether anything changed.
pub(crate) fn apply_google_data_controls_update(
    record: &mut GoogleManagedDataControlsRecord,
    command: &UpdateGoogleDataControlsCommand,
    now: i64,
) -> Result<bool, String> {
    let mut next_cmek = record.cmek.clone();
    let mut next_storage = record.storage.clone();
    let mut changed = false;

    if let Some(cmek_update) = &command.cmek {
        changed |= apply_cmek_update(&mut next_cmek, cmek_update, now)?;
    }
    if let Some(storage_update) = &command.storage {
        changed |= apply_storage_update(&mut next_storage, storage_update, now)?;
    }

    if changed {
        record.cmek = next_cmek;
        record.storage = next_storage;
        record.updated_at = record.updated_at.max(now);
    }
    Ok(changed)
}

fn apply_cmek_update(
    state: &mut GoogleCmekControlState,
    update: &GoogleCmekControlUpdate,
    now: i64,
) -> Result<bool, String> {
    let expires_at = now.saturating_add(RETIREMENT_RETENTION_MS);
    match update {
        GoogleCmekControlUpdate::Disabled => match state {
            GoogleCmekControlState::Disabled { .. } => Ok(false),
            GoogleCmekControlState::Enabled {
                external_key_ids,
                retired_keys,
                ..
            } => {
                let mut retired = retired_keys.clone();
                for (region, key_id) in external_key_ids.iter() {
                    retired.push(GoogleRetiredKey {
                        expires_at,
                        external_key_id: key_id.clone(),
                        region: region.clone(),
                    });
                }
                retired.sort_by(|a, b| {
                    (a.expires_at, &a.region, &a.external_key_id).cmp(&(
                        b.expires_at,
                        &b.region,
                        &b.external_key_id,
                    ))
                });
                *state = GoogleCmekControlState::Disabled {
                    retired_keys: retired,
                };
                Ok(true)
            }
        },
        GoogleCmekControlUpdate::Enabled { external_key_ids } => {
            let (mut keys, mut retired, mut validated, was_disabled) = match state {
                GoogleCmekControlState::Disabled { retired_keys } => {
                    (BTreeMap::new(), retired_keys.clone(), BTreeMap::new(), true)
                }
                GoogleCmekControlState::Enabled {
                    external_key_ids: existing,
                    retired_keys,
                    validated_at,
                } => (
                    existing.clone(),
                    retired_keys.clone(),
                    validated_at.clone(),
                    false,
                ),
            };
            let mut changed = was_disabled;
            if let Some(patch) = external_key_ids {
                for (region, value) in patch {
                    if region.trim().is_empty() {
                        return Err("cmek region code must be non-empty".into());
                    }
                    match value {
                        Some(key_id) => {
                            if key_id.trim().is_empty() {
                                return Err(format!(
                                    "cmek external_key_ids.{region} must be non-empty"
                                ));
                            }
                            if let Some(previous) = keys.get(region)
                                && previous != key_id
                            {
                                retired.push(GoogleRetiredKey {
                                    expires_at,
                                    external_key_id: previous.clone(),
                                    region: region.clone(),
                                });
                            }
                            if keys.get(region) != Some(key_id) {
                                keys.insert(region.clone(), key_id.clone());
                                validated.insert(region.clone(), now);
                                changed = true;
                            }
                        }
                        None => {
                            if let Some(previous) = keys.remove(region) {
                                validated.remove(region);
                                retired.push(GoogleRetiredKey {
                                    expires_at,
                                    external_key_id: previous,
                                    region: region.clone(),
                                });
                                changed = true;
                            }
                        }
                    }
                }
            }
            if keys.is_empty() {
                return Err("cmek requires at least one region key while enabled".into());
            }
            retired.sort_by(|a, b| {
                (a.expires_at, &a.region, &a.external_key_id).cmp(&(
                    b.expires_at,
                    &b.region,
                    &b.external_key_id,
                ))
            });
            *state = GoogleCmekControlState::Enabled {
                external_key_ids: keys,
                retired_keys: retired,
                validated_at: validated,
            };
            Ok(changed)
        }
    }
}

fn apply_storage_update(
    state: &mut GoogleStorageControlState,
    update: &GoogleStorageControlUpdate,
    now: i64,
) -> Result<bool, String> {
    let expires_at = now.saturating_add(RETIREMENT_RETENTION_MS);
    match update {
        GoogleStorageControlUpdate::Disabled => match state {
            GoogleStorageControlState::Disabled { .. } => Ok(false),
            GoogleStorageControlState::Enabled {
                buckets,
                retired_buckets,
                ..
            } => {
                let mut retired = retired_buckets.clone();
                for (region, bucket) in buckets.iter() {
                    retired.push(GoogleRetiredBucket {
                        bucket_name: bucket.bucket_name.clone(),
                        expires_at,
                        project_number: bucket.project_number.clone(),
                        region: region.clone(),
                    });
                }
                retired.sort_by(|a, b| {
                    (a.expires_at, &a.region, &a.project_number, &a.bucket_name).cmp(&(
                        b.expires_at,
                        &b.region,
                        &b.project_number,
                        &b.bucket_name,
                    ))
                });
                *state = GoogleStorageControlState::Disabled {
                    retired_buckets: retired,
                };
                Ok(true)
            }
        },
        GoogleStorageControlUpdate::Enabled { buckets } => {
            let (mut current_buckets, mut retired, mut validated, was_disabled) = match state {
                GoogleStorageControlState::Disabled { retired_buckets } => (
                    BTreeMap::new(),
                    retired_buckets.clone(),
                    BTreeMap::new(),
                    true,
                ),
                GoogleStorageControlState::Enabled {
                    buckets: existing,
                    retired_buckets,
                    validated_at,
                } => (
                    existing.clone(),
                    retired_buckets.clone(),
                    validated_at.clone(),
                    false,
                ),
            };
            let mut changed = was_disabled;
            if let Some(patch) = buckets {
                for (region, value) in patch {
                    if region.trim().is_empty() {
                        return Err("storage region code must be non-empty".into());
                    }
                    match value {
                        Some(bucket) => {
                            if bucket.bucket_name.trim().is_empty()
                                || bucket.project_number.trim().is_empty()
                            {
                                return Err(format!(
                                    "storage buckets.{region} requires non-empty bucket_name and project_number"
                                ));
                            }
                            if let Some(previous) = current_buckets.get(region)
                                && previous != bucket
                            {
                                retired.push(GoogleRetiredBucket {
                                    bucket_name: previous.bucket_name.clone(),
                                    expires_at,
                                    project_number: previous.project_number.clone(),
                                    region: region.clone(),
                                });
                            }
                            if current_buckets.get(region) != Some(bucket) {
                                current_buckets.insert(region.clone(), bucket.clone());
                                validated.insert(region.clone(), now);
                                changed = true;
                            }
                        }
                        None => {
                            if let Some(previous) = current_buckets.remove(region) {
                                validated.remove(region);
                                retired.push(GoogleRetiredBucket {
                                    bucket_name: previous.bucket_name,
                                    expires_at,
                                    project_number: previous.project_number,
                                    region: region.clone(),
                                });
                                changed = true;
                            }
                        }
                    }
                }
            }
            if current_buckets.is_empty() {
                return Err("storage requires at least one region bucket while enabled".into());
            }
            let mut unique_buckets = BTreeSet::new();
            for bucket in current_buckets.values() {
                if !unique_buckets.insert((&bucket.project_number, &bucket.bucket_name)) {
                    return Err("a bucket can serve only one region".into());
                }
            }
            retired.sort_by(|a, b| {
                (a.expires_at, &a.region, &a.project_number, &a.bucket_name).cmp(&(
                    b.expires_at,
                    &b.region,
                    &b.project_number,
                    &b.bucket_name,
                ))
            });
            *state = GoogleStorageControlState::Enabled {
                buckets: current_buckets,
                retired_buckets: retired,
                validated_at: validated,
            };
            Ok(changed)
        }
    }
}
