// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

use super::{converged_session_bundle, outbox, replay};

/// Read the PostgreSQL policy for Session roots, replay and outbox delivery.
pub(super) fn postgres_migration_profiles(
    baseline: Option<&MigrationReleaseBaseline>,
) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
    let dialect = Dialect::Postgres;
    let complete = crate::schema::session_release_bundle(baseline, dialect)?;
    let mut profiles = current_release_profiles(
        &[
            complete,
            converged_session_bundle()?,
            outbox::delivery_bundle()?,
        ],
        dialect,
        baseline,
    )?;
    let replay = replay::replay_bundle_definition()?;
    if let Some(baseline) = baseline {
        baseline.validate_bundle_knowledge(&replay, dialect)?;
    }
    profiles.push(replay.release_profile(
        dialect,
        replay::REPLAY_MIGRATION_TARGET,
        replay::REPLAY_COMPATIBLE_VERSIONS,
    )?);
    Ok(profiles)
}
