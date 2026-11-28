// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{
    Dialect, MigrationError, MigrationReleaseBaseline, MigrationReleaseProfile,
    current_release_profiles,
};

use super::{BUNDLE_ID, PostgresSandboxExecutionPolicyStore, postgres_bundles};

impl PostgresSandboxExecutionPolicyStore {
    /// Read the release policy for the PostgreSQL histories this store selects.
    pub fn postgres_migration_profiles(
        baseline: Option<&MigrationReleaseBaseline>,
    ) -> Result<Vec<MigrationReleaseProfile>, MigrationError> {
        let published_checksum = baseline
            .map(|baseline| baseline.history_anchor(BUNDLE_ID, 1))
            .transpose()?
            .flatten();
        let (published, converged) = postgres_bundles(published_checksum)?;
        current_release_profiles(&[published, converged], Dialect::Postgres, baseline)
    }
}
