// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

use super::{PostgresCatalogRepo, catalog_bundle};

impl PostgresCatalogRepo {
    /// Read the store's PostgreSQL release policy without opening a database.
    pub fn postgres_migration_profiles(
        baseline: Option<&MigrationReleaseBaseline>,
    ) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
        current_release_profiles(&[catalog_bundle()?], Dialect::Postgres, baseline)
    }
}
