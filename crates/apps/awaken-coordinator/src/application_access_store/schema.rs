// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Portable migration bundle for the sole Coordinator application-access repository; this
// @formal reason: is product-requirement classification, not a formal-proof claim.
//! Portable schema authority for Coordinator application access.

use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};

pub(super) const NAMESPACE: &str = "application_access";

pub(super) fn bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        "awaken.coordinator.application_access",
        vec![Migration::new(
            1,
            "durable short-lived application capabilities",
            "CREATE TABLE {prefix}_credential (\
                token_id TEXT PRIMARY KEY, \
                token_hash TEXT NOT NULL UNIQUE, \
                workspace_id TEXT NOT NULL, \
                created_at_unix_ms BIGINT NOT NULL, \
                expires_at_unix_ms BIGINT NOT NULL, \
                revoked_at_unix_ms BIGINT, \
                grant_json TEXT NOT NULL); \
             CREATE INDEX {prefix}_credential_expiry \
                ON {prefix}_credential(expires_at_unix_ms); \
             CREATE INDEX {prefix}_credential_revocation \
                ON {prefix}_credential(revoked_at_unix_ms)",
        )?],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_access_release_profile_uses_the_private_schema_authority() {
        // C1 an external composing product needs PostgreSQL migration metadata;
        // C2 no database URL, credential clock or runtime store is constructed.
        // R1 C1+C2 -> the public read-only projection has exactly this owner's
        // strict V1 target/window and canonical receipt. It exposes no SQL and
        // cannot accidentally select a Session or IAM bundle instead.
        let export = super::super::ApplicationAccessStore::postgres_migration_profile;
        let profile = export(None).unwrap();
        assert_eq!(
            profile.context(),
            "awaken.coordinator.application_access",
            "R1"
        );
        assert_eq!(profile.migration_target_version(), 1, "R1");
        assert_eq!(profile.compatible_versions(), 1..=1, "R1");
        assert_eq!(profile.known_receipts().len(), 1, "R1");
        let receipt = &profile.known_receipts()[0];
        assert_eq!(receipt.version(), 1, "R1");
        assert_eq!(
            receipt.checksum(),
            bundle().unwrap().migrations()[0]
                .checksum_for(awaken_scoped_migration::Dialect::Postgres),
            "R1"
        );
        // C3 supplied V1 knowledge. R2 an exact checksum projects the same
        // policy; R3 a drifted checksum fails before metadata can be returned.
        let baseline = |checksum: &str| -> awaken_scoped_migration::MigrationReleaseBaseline {
            serde_json::from_value(serde_json::json!({
                "schema_version": 2,
                "contexts": [{
                    "context": profile.context(),
                    "known_receipts": [{"version": 1, "checksum": checksum}]
                }]
            }))
            .unwrap()
        };
        assert_eq!(
            export(Some(&baseline(receipt.checksum()))).unwrap(),
            profile,
            "R2"
        );
        assert!(
            matches!(
                export(Some(&baseline(&"f".repeat(64)))),
                Err(MigrationError::ChecksumMismatch { version: 1, .. })
            ),
            "R3"
        );
    }

    #[test]
    fn application_access_schema_has_one_dense_authority_stream() {
        // Cause/effect rule DB-R1: one application credential aggregate (C1)
        // and no Session/IAM shadow tables (C2) yield exactly one V1 migration
        // (E1) under the Coordinator-owned namespace.
        let bundle = bundle().expect("application access bundle");
        assert_eq!(
            bundle
                .migrations()
                .iter()
                .map(Migration::version)
                .collect::<Vec<_>>(),
            vec![1],
            "DB-R1"
        );
        let sql = bundle.migrations()[0].sql_for(awaken_scoped_migration::Dialect::Sqlite);
        assert!(!sql.contains("session"), "DB-R1");
        assert!(!sql.contains("role"), "DB-R1");
        assert!(!sql.contains("secret "), "DB-R1");
        assert!(!sql.contains("authority_id"), "DB-R1");
        assert!(!sql.contains("application_scope"), "DB-R1");
        assert!(!sql.contains("actor_key"), "DB-R1");
    }
}
