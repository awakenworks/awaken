// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Library-only PostgreSQL release profile exporter for downstream embedders
// @formal reason: (awaken-flow / awaken-cloud); never invoked by served HTTP routes.
use awaken_scoped_migration::{Dialect, MigrationBundle, MigrationError, MigrationReleaseBaseline};

use super::{BUNDLE_ID, append_current_tail, expanded, published_session_stream};

// The release exporter selects immutable history from checksum hints. Only
// the apply path below may use database receipts to choose pre-convergence.
pub(crate) fn session_release_bundle(
    baseline: Option<&MigrationReleaseBaseline>,
    dialect: Dialect,
) -> Result<MigrationBundle, MigrationError> {
    let v1_checksum = baseline
        .map(|baseline| baseline.history_anchor(BUNDLE_ID, 1))
        .transpose()?
        .flatten();
    let v15_checksum = if v1_checksum == Some(expanded::V1_CHECKSUM) {
        baseline
            .map(|baseline| baseline.history_anchor(BUNDLE_ID, 15))
            .transpose()?
            .flatten()
    } else {
        None
    };
    let stream = published_session_stream(v1_checksum, v15_checksum);
    append_current_tail(stream.bundle()?, dialect)
}
