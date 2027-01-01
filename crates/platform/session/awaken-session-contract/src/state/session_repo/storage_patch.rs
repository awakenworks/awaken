// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Serializes fields of an already validated replacement, not a state transition.
//! Sparse serialization of an already admitted Session replacement.

use super::PersistedSession;
use serde::Serialize;
use serde_json::{Map, Value};

/// Compile wire fields against the validated predecessor. The complete
/// replacement validator remains responsible for authority and history laws.
#[doc(hidden)]
pub fn session_storage_patch(
    current: &PersistedSession,
    next: &PersistedSession,
) -> Result<(String, Vec<&'static str>, String), serde_json::Error> {
    let mut aggregate = Map::new();
    let mut replaced = Vec::new();
    let mut append = Map::new();

    macro_rules! field {
        ($name:ident) => {
            field!($name, stringify!($name))
        };
        ($name:ident, $wire:expr) => {
            if current.$name != next.$name {
                replaced.push($wire);
                put(&mut aggregate, $wire, &next.$name)?;
            }
        };
    }
    macro_rules! optional {
        ($name:ident) => {
            if current.$name != next.$name {
                replaced.push(stringify!($name));
                if let Some(value) = &next.$name {
                    put(&mut aggregate, stringify!($name), value)?;
                }
            }
        };
    }

    // These two coordinates also validate the sparse envelope in SQL.
    put(&mut aggregate, "session_id", &next.session_id)?;
    put(&mut aggregate, "revision", &next.revision)?;
    replaced.extend(["session_id", "revision"]);
    optional!(private_binding);
    optional!(update_history);
    optional!(initial_agent_configuration);
    optional!(created_at_unix_ms);
    optional!(updated_at_unix_ms);
    field!(baseline);
    field!(title);
    field!(metadata);
    field!(tools);
    field!(event_batches);
    field!(activity_epoch);
    field!(active_activity_epochs);
    optional!(running_interval);
    field!(runtime_active_millis);
    field!(usage_cursor);
    field!(budget);
    field!(environment);
    optional!(environment_materialization);
    field!(mcp);
    field!(resources);
    field!(realization);
    field!(realization_progress);
    field!(execution, "status");
    field!(disposition);
    optional!(retention_policy);
    optional!(permission_configuration);
    field!(terminal_cleanup);

    // These cumulative vectors normally extend a prefix. Serialize just
    // the tail, while retaining the same field/header codec for reassembly.
    match (&current.run_activities, &next.run_activities) {
        (Some(before), Some(after))
            if before.unrecorded == after.unrecorded
                && after.records.starts_with(&before.records) =>
        {
            if before.records.len() < after.records.len() {
                put(
                    &mut append,
                    "activities",
                    &after.records[before.records.len()..],
                )?;
            }
        }
        _ => optional!(run_activities),
    }
    let before = &current.closed_runtime_intervals;
    let after = &next.closed_runtime_intervals;
    if before != after {
        if !before.is_empty() && after.starts_with(before) {
            put(&mut append, "closed_offset", &before.len())?;
            put(&mut append, "closed_intervals", &after[before.len()..])?;
        } else {
            replaced.push("closed_runtime_intervals");
            if !after.is_empty() {
                put(&mut aggregate, "closed_runtime_intervals", after)?;
            }
        }
    }
    let document = serde_json::json!({"format": "awaken.session.v2", "aggregate": aggregate});
    Ok((
        document.to_string(),
        replaced,
        Value::Object(append).to_string(),
    ))
}

fn put<T: Serialize + ?Sized>(
    fields: &mut Map<String, Value>,
    name: &'static str,
    value: &T,
) -> Result<(), serde_json::Error> {
    fields.insert(name.to_owned(), serde_json::to_value(value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        SessionAggregate, SessionRetentionPolicyPatch, SessionRevision,
        session_repo::mutation_tests,
    };

    #[test]
    fn session_storage_patch_tracks_retention_policy_set_update_and_clear_to_none() {
        // P1-4 decision table for Postgres compact sparse-patch equivalence:
        // S1 None -> Some(A): `"retention_policy"` in replaced AND present in aggregate JSON;
        // S2 Some(A) -> Some(B): `"retention_policy"` in replaced AND updated in aggregate JSON;
        // S3 Some(B) -> Some(B): `"retention_policy"` NOT in replaced;
        // S4 Some(B) -> None: `"retention_policy"` in replaced AND absent from aggregate JSON
        //    (so `managed_session_pack` removes the key instead of keeping stale policy).
        let base = mutation_tests::session("sesn_patch_ret", SessionRevision(1));

        let mut agg_a = SessionAggregate::try_from(base.clone()).unwrap();
        agg_a
            .apply_retention_policy_patch(&SessionRetentionPolicyPatch::new(
                Some(Some(120)),
                Some(Some(3_600)),
                None,
            ))
            .unwrap();
        let with_a = agg_a.into_snapshot();

        // S1: None -> Some(A)
        let (doc1, replaced1, _) = session_storage_patch(&base, &with_a).unwrap();
        assert!(replaced1.contains(&"retention_policy"), "S1 replaced");
        let parsed1: Value = serde_json::from_str(&doc1).unwrap();
        assert_eq!(
            parsed1["aggregate"]["retention_policy"]["idle_suspend_after_secs"],
            120
        );
        assert_eq!(
            parsed1["aggregate"]["retention_policy"]["idle_archive_after_secs"],
            3_600
        );

        // S2: Some(A) -> Some(B)
        let mut agg_b = SessionAggregate::try_from(with_a.clone()).unwrap();
        agg_b
            .apply_retention_policy_patch(&SessionRetentionPolicyPatch::new(
                Some(None),
                None,
                Some(Some(86_400)),
            ))
            .unwrap();
        let with_b = agg_b.into_snapshot();
        let (doc2, replaced2, _) = session_storage_patch(&with_a, &with_b).unwrap();
        assert!(replaced2.contains(&"retention_policy"), "S2 replaced");
        let parsed2: Value = serde_json::from_str(&doc2).unwrap();
        assert!(
            parsed2["aggregate"]["retention_policy"]
                .get("idle_suspend_after_secs")
                .is_none()
        );
        assert_eq!(
            parsed2["aggregate"]["retention_policy"]["archived_delete_after_secs"],
            86_400
        );

        // S3: Unchanged Some(B) -> Some(B)
        let (_doc3, replaced3, _) = session_storage_patch(&with_b, &with_b).unwrap();
        assert!(!replaced3.contains(&"retention_policy"), "S3 unchanged");

        // S4: Cleared Some(B) -> None
        let mut agg_none = SessionAggregate::try_from(with_b.clone()).unwrap();
        agg_none
            .apply_retention_policy_patch(&SessionRetentionPolicyPatch::new(
                None,
                Some(None),
                Some(None),
            ))
            .unwrap();
        let cleared = agg_none.into_snapshot();
        assert!(crate::state::session_retention_policy(&cleared).is_none());
        let (doc4, replaced4, _) = session_storage_patch(&with_b, &cleared).unwrap();
        assert!(replaced4.contains(&"retention_policy"), "S4 replaced");
        let parsed4: Value = serde_json::from_str(&doc4).unwrap();
        assert!(
            parsed4["aggregate"].get("retention_policy").is_none(),
            "S4 cleared field must be omitted from aggregate JSON so compact removes it"
        );
    }
}
