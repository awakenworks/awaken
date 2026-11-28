// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

/// Describe the schemas opened by the PostgreSQL Resources composition.
/// Object byte backing still retains the PostgreSQL File catalog.
pub fn postgres_migration_profiles(
    baseline: Option<&MigrationReleaseBaseline>,
) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
    let mut profiles =
        awaken_resource_store::PostgresResourceStore::postgres_migration_profiles(baseline)?;
    profiles.extend(current_release_profiles(
        &[awaken_file_store::schema::file_store_bundle()?],
        Dialect::Postgres,
        baseline,
    )?);
    profiles.extend(
        awaken_memory_store::PostgresMemoryRepository::postgres_migration_profiles(baseline)?,
    );
    profiles.extend(awaken_skill_store::PgSkillStore::postgres_migration_profiles(baseline)?);
    Ok(profiles)
}
