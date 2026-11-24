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
