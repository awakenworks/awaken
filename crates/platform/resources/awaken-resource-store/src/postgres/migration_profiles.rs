// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

use super::{PostgresResourceStore, resource_reclamation_bundle, resource_registry_bundle};

impl PostgresResourceStore {
    /// Read the store's PostgreSQL release policy without opening a database.
    pub fn postgres_migration_profiles(
        baseline: Option<&MigrationReleaseBaseline>,
    ) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
        current_release_profiles(
            &[resource_reclamation_bundle()?, resource_registry_bundle()?],
            Dialect::Postgres,
            baseline,
        )
    }
}
