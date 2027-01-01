// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Portable execution slot ledger schema shared by SQLite and PostgreSQL backends.
//! Portable migration schema for the per-workspace execution slot ledger.

use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};

pub const SLOT_LEDGER_BUNDLE_ID: &str = "awaken.execution_slot_ledger";
pub const SLOT_LEDGER_NAMESPACE: &str = "execution_slot";

/// Portable migration bundle shared by SQLite and PostgreSQL slot stores.
pub fn execution_slot_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        SLOT_LEDGER_BUNDLE_ID,
        vec![
            Migration::new(
                1,
                "per-workspace execution capacity slot ledger",
                "CREATE TABLE {prefix}_ledger (\
                     workspace_id TEXT PRIMARY KEY CHECK (length(workspace_id) > 0), \
                     payload_json TEXT NOT NULL\
                 )",
            )?,
            Migration::new(
                2,
                "run-to-workspace execution slot ownership index",
                "CREATE TABLE {prefix}_run_index (\
                     run_id TEXT PRIMARY KEY CHECK (length(run_id) > 0), \
                     workspace_id TEXT NOT NULL CHECK (length(workspace_id) > 0)\
                 )",
            )?,
        ],
    )
}
