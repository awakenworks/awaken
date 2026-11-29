// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use super::{ApplicationAccessStore, schema};

impl ApplicationAccessStore {
    /// Export canonical PostgreSQL release metadata without opening a database
    /// or constructing the runtime credential authority. The schema stays private.
    pub fn postgres_migration_profile(
        baseline: Option<&awaken_scoped_migration::MigrationReleaseBaseline>,
    ) -> Result<
        awaken_scoped_migration::MigrationReleaseProfile,
        awaken_scoped_migration::MigrationError,
    > {
        let dialect = awaken_scoped_migration::Dialect::Postgres;
        let bundle = schema::bundle()?;
        if let Some(baseline) = baseline {
            baseline.validate_bundle_knowledge(&bundle, dialect)?;
        }
        bundle.current_release_profile(dialect)
    }
}
