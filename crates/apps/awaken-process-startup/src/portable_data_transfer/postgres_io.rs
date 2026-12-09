// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: PostgreSQL + ObjectFileStore source and sink for portable logical snapshots
// @formal reason: (ADR-0109); enforces zero DDL, workspace binding verification (FM5),
// @formal reason: ObjectFileStore blob transfer (FM3), FK ordering, and atomic transactions (FM7).
//! PostgreSQL + optional `ObjectFileStore` source and sink for portable data
//! transfer. Entry points accept pre-opened pools and an injectable
//! `Option<Arc<dyn FileStore>>` so production CLI and deterministic integration
//! tests run the exact same code path.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use awaken_resource_contract::{FileStore, content_id};
use base64::Engine as _;
use futures_util::TryStreamExt as _;
use sqlx::Row as _;

use super::archive::{
    EXPORT_SCHEMA_VERSION, ExportArchiveWriter, ExportBlobEntry, ExportManifest, ExportSkillEntry,
    ExportTableEntry, PortableValue, VerifiedExportArchive,
};
use super::{
    TableTransferClass, classify_table, domain_for_pg_table, hex_encode_utf8, is_credential_table,
    is_preseeded_migration_table, is_trigger_populated_table, quote_ident,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PgColumnInfo {
    pub(super) name: String,
    pub(super) data_type: String,
    pub(super) udt_name: String,
    pub(super) is_nullable: bool,
    pub(super) is_identity: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum TypedPgValue {
    Bool(Option<bool>),
    Int16(Option<i16>),
    Int32(Option<i32>),
    Int64(Option<i64>),
    Float32(Option<f32>),
    Float64(Option<f64>),
    Bytes(Option<Vec<u8>>),
    Text(Option<String>),
}

/// Export from one or more PostgreSQL database URLs (plus optional external
/// `ObjectFileStore`) into a portable logical snapshot archive.
pub(super) async fn export_from_postgres_urls(
    domain_urls: &BTreeMap<String, String>,
    object_file_store: Option<Arc<dyn FileStore>>,
    output: &Path,
    json: bool,
    now_ms: u64,
) -> Result<String, String> {
    let distinct_urls: BTreeSet<String> = domain_urls.values().cloned().collect();
    if distinct_urls.is_empty() {
        return Err("no PostgreSQL source database URL resolved".to_owned());
    }
    let mut pools = BTreeMap::new();
    for url in &distinct_urls {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| format!("connect PostgreSQL source: {error}"))?;
        pools.insert(url.clone(), pool);
    }
    let result = export_from_postgres_pools(&pools, object_file_store, output, json, now_ms).await;
    close_pg_pools(pools).await;
    result
}

/// Open a PostgreSQL `REPEATABLE READ READ ONLY` transaction so every schema
/// query, workspace binding read, skill scan, and table export against one
/// database reads from a single consistent MVCC snapshot.
pub(super) async fn begin_pg_export_snapshot_tx(
    pool: &sqlx::PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, String> {
    pool.begin_with("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|error| format!("begin REPEATABLE READ snapshot tx on PostgreSQL: {error}"))
}

/// Core PostgreSQL + `ObjectFileStore` export over caller-owned pools (constant-memory streaming).
pub(super) async fn export_from_postgres_pools(
    pools: &BTreeMap<String, sqlx::PgPool>,
    object_file_store: Option<Arc<dyn FileStore>>,
    output: &Path,
    json: bool,
    now_ms: u64,
) -> Result<String, String> {
    let mut writer = ExportArchiveWriter::create(output, now_ms)?;
    let mut table_entries = Vec::new();
    let mut skill_entries = Vec::new();
    let mut blob_entries = Vec::new();
    let mut seen_tables = BTreeSet::new();
    let mut platform_workspace_id: Option<String> = None;

    for pool in pools.values() {
        let mut tx = begin_pg_export_snapshot_tx(pool).await?;
        let schema = inspect_pg_schema(&mut *tx).await?;

        // Read authoritative platform_workspace_id from awaken_installation_binding if present.
        if schema.contains_key("awaken_installation_binding")
            && let Some(bound_ws) = read_pg_bound_workspace_id(&mut *tx).await?
        {
            if let Some(existing) = &platform_workspace_id {
                if existing != &bound_ws {
                    return Err(format!(
                        "workspace_identity_mismatch: source PostgreSQL databases carry conflicting workspace bindings ({existing:?} vs {bound_ws:?})"
                    ));
                }
            } else {
                platform_workspace_id = Some(bound_ws);
            }
        }

        // Stream PgSkillStore rows into canonical `skills/<hex(ws)>/<hex(skill)>.json` entries.
        if schema.contains_key("skill_store_aggregate") {
            let mut row_stream = sqlx::query(
                "SELECT workspace_id, id, data FROM skill_store_aggregate ORDER BY workspace_id, id",
            )
            .fetch(&mut *tx);
            while let Some(row) = row_stream
                .try_next()
                .await
                .map_err(|error| format!("export skill_store_aggregate: {error}"))?
            {
                let ws: String = row
                    .try_get("workspace_id")
                    .map_err(|error| format!("decode skill workspace_id: {error}"))?;
                let id: String = row
                    .try_get("id")
                    .map_err(|error| format!("decode skill id: {error}"))?;
                let data: String = row
                    .try_get("data")
                    .map_err(|error| format!("decode skill data: {error}"))?;
                let archive_path = format!(
                    "skills/{}/{}.json",
                    hex_encode_utf8(&ws),
                    hex_encode_utf8(&id)
                );
                let (sha256, _) = writer.write_bytes_entry(&archive_path, data.as_bytes())?;
                skill_entries.push(ExportSkillEntry {
                    workspace_id: ws,
                    skill_id: id,
                    path: archive_path,
                    sha256,
                });
            }
        }

        for (table, cols) in &schema {
            match classify_table(table) {
                Some(
                    TableTransferClass::LedgerOrInternal
                    | TableTransferClass::PostgresOnly
                    | TableTransferClass::SkillAggregate,
                ) => continue,
                // When exporting from PostgresObject, external FileStore owns blob bytes.
                Some(TableTransferClass::FileBlob) if object_file_store.is_some() => continue,
                Some(
                    TableTransferClass::FileBlob
                    | TableTransferClass::Credential(_)
                    | TableTransferClass::DomainData(_),
                )
                | None => {}
            }
            if !seen_tables.insert(table.clone()) {
                continue;
            }
            let col_infos: Vec<&PgColumnInfo> = cols.values().collect();
            if col_infos.is_empty() {
                continue;
            }
            let entry = export_pg_table(&mut tx, table, &col_infos, &mut writer).await?;
            table_entries.push(entry);
        }

        tx.commit().await.map_err(|error| {
            format!("commit REPEATABLE READ snapshot tx on PostgreSQL: {error}")
        })?;
    }

    // Export external ObjectFileStore blobs one blob at a time (FM3 bidirectional support).
    if let Some(file_store) = object_file_store {
        let blob_ids = file_store
            .list()
            .await
            .map_err(|error| format!("object_store_error: list blobs: {error}"))?;
        for blob_id in blob_ids {
            let bytes = file_store
                .get(&blob_id)
                .await
                .map_err(|error| format!("object_store_error: read blob {blob_id}: {error}"))?
                .ok_or_else(|| {
                    format!("object_store_error: listed blob {blob_id} disappeared during export")
                })?;
            let archive_path = format!("blobs/{}.bin", hex_encode_utf8(&blob_id));
            let (sha256, size_bytes) = writer.write_bytes_entry(&archive_path, &bytes)?;
            drop(bytes);
            blob_entries.push(ExportBlobEntry {
                blob_id,
                size_bytes,
                path: archive_path,
                sha256,
            });
        }
    }

    let has_sealed_credentials = table_entries
        .iter()
        .any(|entry| is_credential_table(&entry.table) && entry.row_count > 0);
    let total_rows: u64 = table_entries.iter().map(|e| e.row_count).sum();
    let manifest = ExportManifest {
        schema: EXPORT_SCHEMA_VERSION,
        source_backend: "postgres".to_owned(),
        source_layout_version: None,
        created_at_unix_ms: now_ms,
        platform_workspace_id: platform_workspace_id.clone(),
        includes_seal_key: false,
        has_sealed_credentials,
        seal_key_fingerprint: None,
        seal_key_sha256: None,
        tables: table_entries.clone(),
        skills: skill_entries.clone(),
        object_blobs: blob_entries.clone(),
        checkpoints: Vec::new(),
    };

    writer.finish(&manifest)?;

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "source_backend": "postgres",
            "snapshot_isolation": "repeatable_read_read_only",
            "output": output,
            "platform_workspace_id": platform_workspace_id,
            "tables": table_entries.len(),
            "rows": total_rows,
            "skills": skill_entries.len(),
            "object_blobs": blob_entries.len(),
            "has_sealed_credentials": has_sealed_credentials,
        }))
        .map_err(|error| format!("encode export report: {error}"));
    }

    Ok(format!(
        "Exported portable logical snapshot to {}\n  source        : postgres\n  snapshot      : repeatable read read-only MVCC transaction\n  workspace id  : {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  object blobs  : {}",
        output.display(),
        platform_workspace_id.as_deref().unwrap_or("(none)"),
        table_entries.len(),
        total_rows,
        skill_entries.len(),
        blob_entries.len(),
    ))
}

async fn export_pg_table(
    conn: &mut sqlx::PgConnection,
    table: &str,
    col_infos: &[&PgColumnInfo],
    writer: &mut ExportArchiveWriter,
) -> Result<ExportTableEntry, String> {
    // Select each column cast to a wire-safe representation (`::text` for json/jsonb/timestamptz/uuid)
    // so `sqlx` decodes every PostgreSQL type losslessly without extra feature crates.
    let select_exprs: Vec<String> = col_infos
        .iter()
        .map(|col| {
            let ident = quote_ident(&col.name);
            match col.data_type.as_str() {
                "boolean" | "smallint" | "integer" | "bigint" | "real" | "double precision"
                | "bytea" | "text" | "character varying" | "character" => ident,
                _ => format!("{ident}::text AS {ident}"),
            }
        })
        .collect();
    let select_sql = format!(
        "SELECT {} FROM {}",
        select_exprs.join(", "),
        quote_ident(table)
    );
    let domain = domain_for_pg_table(table);
    let archive_path = format!("tables/{domain}/{table}.jsonl");
    let mut entry_writer = writer.start_entry(&archive_path)?;
    let mut row_count = 0u64;
    {
        // Audited: table and column names verified directly against `information_schema.columns`.
        let mut row_stream = sqlx::query(sqlx::AssertSqlSafe(select_sql)).fetch(conn);
        while let Some(row) = row_stream
            .try_next()
            .await
            .map_err(|error| format!("select rows from PostgreSQL table {table}: {error}"))?
        {
            let mut cells = Vec::with_capacity(col_infos.len());
            for (idx, col) in col_infos.iter().enumerate() {
                cells.push(read_pg_cell(&row, idx, table, col)?);
            }
            serde_json::to_writer(&mut entry_writer, &cells)
                .map_err(|error| format!("encode row for {table}: {error}"))?;
            entry_writer
                .write_all(b"\n")
                .map_err(|error| format!("write row newline for {table}: {error}"))?;
            row_count += 1;
        }
    }
    let (sha256, _) = entry_writer.finish();
    Ok(ExportTableEntry {
        domain: domain.to_owned(),
        table: table.to_owned(),
        columns: col_infos.iter().map(|c| c.name.clone()).collect(),
        row_count,
        path: archive_path,
        sha256,
    })
}

fn read_pg_cell(
    row: &sqlx::postgres::PgRow,
    idx: usize,
    table: &str,
    col: &PgColumnInfo,
) -> Result<PortableValue, String> {
    match col.data_type.as_str() {
        "boolean" => {
            let v: Option<bool> = row
                .try_get(idx)
                .map_err(|error| format!("decode bool {table}.{}: {error}", col.name))?;
            Ok(match v {
                Some(true) => PortableValue::Int { i: 1 },
                Some(false) => PortableValue::Int { i: 0 },
                None => PortableValue::Null,
            })
        }
        "smallint" => {
            let v: Option<i16> = row
                .try_get(idx)
                .map_err(|error| format!("decode smallint {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |n| PortableValue::Int {
                i: i64::from(n),
            }))
        }
        "integer" => {
            let v: Option<i32> = row
                .try_get(idx)
                .map_err(|error| format!("decode integer {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |n| PortableValue::Int {
                i: i64::from(n),
            }))
        }
        "bigint" => {
            let v: Option<i64> = row
                .try_get(idx)
                .map_err(|error| format!("decode bigint {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |i| PortableValue::Int { i }))
        }
        "real" => {
            let v: Option<f32> = row
                .try_get(idx)
                .map_err(|error| format!("decode real {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |f| PortableValue::Real {
                f: f64::from(f),
            }))
        }
        "double precision" => {
            let v: Option<f64> = row
                .try_get(idx)
                .map_err(|error| format!("decode double {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |f| PortableValue::Real { f }))
        }
        "bytea" => {
            let v: Option<Vec<u8>> = row
                .try_get(idx)
                .map_err(|error| format!("decode bytea {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |bytes| PortableValue::Blob {
                b: base64::engine::general_purpose::STANDARD.encode(bytes),
            }))
        }
        _ => {
            let v: Option<String> = row
                .try_get(idx)
                .map_err(|error| format!("decode text {table}.{}: {error}", col.name))?;
            Ok(v.map_or(PortableValue::Null, |s| PortableValue::Text { s }))
        }
    }
}

/// Import from verified archive into PostgreSQL URL(s) + optional `ObjectFileStore`.
pub(super) async fn import_to_postgres_urls(
    archive: &VerifiedExportArchive,
    domain_urls: &BTreeMap<String, String>,
    object_file_store: Option<Arc<dyn FileStore>>,
    dry_run: bool,
    json: bool,
) -> Result<String, String> {
    let distinct_urls: BTreeSet<String> = domain_urls.values().cloned().collect();
    if distinct_urls.is_empty() {
        return Err("no PostgreSQL target database URL resolved".to_owned());
    }
    let mut pools = BTreeMap::new();
    for url in &distinct_urls {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| format!("connect PostgreSQL target: {error}"))?;
        pools.insert(url.clone(), pool);
    }
    let result = import_to_postgres_pools(
        archive,
        domain_urls,
        &pools,
        object_file_store,
        dry_run,
        json,
    )
    .await;
    close_pg_pools(pools).await;
    result
}

/// Core PostgreSQL + `ObjectFileStore` import over caller-owned pools.
pub(super) async fn import_to_postgres_pools(
    archive: &VerifiedExportArchive,
    domain_urls: &BTreeMap<String, String>,
    pools: &BTreeMap<String, sqlx::PgPool>,
    object_file_store: Option<Arc<dyn FileStore>>,
    dry_run: bool,
    json: bool,
) -> Result<String, String> {
    let mut schemas: BTreeMap<String, BTreeMap<String, BTreeMap<String, PgColumnInfo>>> =
        BTreeMap::new();
    let mut fk_edges_by_url: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    for (url, pool) in pools {
        let schema = inspect_pg_schema(pool).await?;
        // FM5: Verify PostgreSQL installation binding workspace identity matches archive.
        if schema.contains_key("awaken_installation_binding") {
            let bound = read_pg_bound_workspace_id(pool).await?;
            verify_pg_workspace_binding(
                archive.manifest.platform_workspace_id.as_deref(),
                bound.as_deref(),
            )?;
        }
        let fks = inspect_pg_foreign_keys(pool).await?;
        schemas.insert(url.clone(), schema);
        fk_edges_by_url.insert(url.clone(), fks);
    }

    // Stream-validate all file blobs destined for external ObjectFileStore when configured (FM3).
    let external_blob_count = if object_file_store.is_some() {
        validate_blobs_for_object_store(archive).await?
    } else {
        0
    };

    // Route every exported table to the exact PG target database that owns it.
    let mut plan_by_url: BTreeMap<String, Vec<&ExportTableEntry>> = BTreeMap::new();
    let mut skipped_iam_tables = Vec::new();
    for entry in &archive.manifest.tables {
        // When target uses PostgresObject (external ObjectFileStore), bytes go to ObjectFileStore,
        // NOT PostgreSQL `file_store_blob`.
        if entry.table == "file_store_blob" && object_file_store.is_some() {
            continue;
        }
        let preferred_url = domain_urls.get(&entry.domain);
        let chosen_url = if let Some(url) = preferred_url
            && schemas
                .get(url)
                .is_some_and(|schema| schema.contains_key(&entry.table))
        {
            Some(url.clone())
        } else {
            let matches: Vec<&String> = schemas
                .iter()
                .filter_map(|(url, schema)| schema.contains_key(&entry.table).then_some(url))
                .collect();
            match matches.as_slice() {
                [only] => Some((*only).clone()),
                [] => None,
                _ => {
                    return Err(format!(
                        "ambiguous PostgreSQL target for table {:?}: table exists in multiple configured databases",
                        entry.table
                    ));
                }
            }
        };

        match chosen_url {
            Some(url) => plan_by_url.entry(url).or_default().push(entry),
            None if entry.domain == "iam" => {
                skipped_iam_tables.push(entry.table.clone());
            }
            None => {
                return Err(format!(
                    "schema_table_missing: PostgreSQL target is missing table {:?} (domain {}); run `awaken database migrate` before importing",
                    entry.table, entry.domain
                ));
            }
        }
    }

    // Locate `skill_store_aggregate` target if archive carries skills.
    let skill_target_url = if archive.manifest.skills.is_empty() {
        None
    } else {
        locate_pg_table_url(domain_urls, &schemas, "resources", "skill_store_aggregate").ok_or_else(
            || {
                "schema_table_missing: archive contains Skill aggregates but PostgreSQL target is missing `skill_store_aggregate`; run `awaken database migrate` first"
                    .to_owned()
            },
        )?
        .into()
    };

    // Locate `file_store_blob` target if archive carries external `object_blobs` AND target is plain PG.
    let pg_blob_target_url = if object_file_store.is_none()
        && !archive.manifest.object_blobs.is_empty()
    {
        locate_pg_table_url(domain_urls, &schemas, "resources", "file_store_blob")
                .ok_or_else(|| {
                    "schema_table_missing: archive contains object blobs but PostgreSQL target is missing `file_store_blob`"
                        .to_owned()
                })?
                .into()
    } else {
        None
    };

    // Pre-flight verification (constant memory): non-empty refusal + full streamed
    // typed value validation across ALL rows before writing anything.
    let mut prepared_by_url: BTreeMap<String, Vec<PreparedPgTable<'_>>> = BTreeMap::new();
    let mut total_tables = 0usize;
    let mut total_rows = 0u64;

    for (url, entries) in &plan_by_url {
        let pool = &pools[url];
        let schema = &schemas[url];
        let fks = &fk_edges_by_url[url];
        let ordered_names = topological_sort_tables(
            &entries.iter().map(|e| e.table.clone()).collect::<Vec<_>>(),
            fks,
        );
        let entry_by_name: BTreeMap<&str, &ExportTableEntry> =
            entries.iter().map(|e| (e.table.as_str(), *e)).collect();

        let mut prepared_tables = Vec::with_capacity(ordered_names.len());
        for table_name in ordered_names {
            let entry = entry_by_name[table_name.as_str()];
            let pg_cols = &schema[&entry.table];
            if !is_preseeded_migration_table(&entry.table) {
                let count_sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&entry.table));
                // Audited: `entry.table` verified present in `information_schema.columns`.
                let existing_rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
                    .fetch_one(pool)
                    .await
                    .map_err(|error| format!("check row count of {}: {error}", entry.table))?;
                if existing_rows > 0 {
                    return Err(format!(
                        "target_not_empty: refusing to import into non-empty PostgreSQL table {:?} ({existing_rows} existing rows); target database must be freshly migrated and empty",
                        entry.table
                    ));
                }
            }

            let mut target_cols = Vec::with_capacity(entry.columns.len());
            for col_name in &entry.columns {
                let Some(info) = pg_cols.get(col_name) else {
                    return Err(format!(
                        "schema_column_missing: PostgreSQL table {:?} is missing exported column {:?}",
                        entry.table, col_name
                    ));
                };
                target_cols.push(info.clone());
            }

            // Stream-validate every cell's PG type conversion without retaining rows in memory.
            let mut validated_rows = 0u64;
            if entry.row_count > 0 {
                let mut rx = archive.stream_table_rows(entry);
                while let Some(row_res) = rx.recv().await {
                    let raw_row = row_res?;
                    validated_rows += 1;
                    for (cell, col_info) in raw_row.iter().zip(&target_cols) {
                        let _ = convert_cell_for_pg(cell, col_info).map_err(|error| {
                            format!(
                                "type_conversion_failed: table {} row {validated_rows} column {}: {error}",
                                entry.table, col_info.name
                            )
                        })?;
                    }
                }
            }

            total_tables += 1;
            total_rows += validated_rows;
            prepared_tables.push(PreparedPgTable {
                entry,
                target_cols,
                identity_cols: pg_cols
                    .values()
                    .filter(|c| c.is_identity)
                    .map(|c| c.name.clone())
                    .collect(),
            });
        }
        prepared_by_url.insert(url.clone(), prepared_tables);
    }

    if let Some(ref skill_url) = skill_target_url {
        let existing_skills: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_store_aggregate")
            .fetch_one(&pools[skill_url])
            .await
            .map_err(|error| format!("check skill_store_aggregate row count: {error}"))?;
        if existing_skills > 0 {
            return Err(format!(
                "target_not_empty: refusing to import skills into non-empty `skill_store_aggregate` ({existing_skills} existing rows)"
            ));
        }
    }

    if let Some(ref blob_url) = pg_blob_target_url {
        let existing_blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_store_blob")
            .fetch_one(&pools[blob_url])
            .await
            .map_err(|error| format!("check file_store_blob row count: {error}"))?;
        if existing_blobs > 0 {
            return Err(format!(
                "target_not_empty: refusing to import object blobs into non-empty `file_store_blob` ({existing_blobs} existing rows)"
            ));
        }
    }

    // Verify ObjectFileStore connectivity in pre-flight (including --dry-run!).
    if let Some(ref fs_store) = object_file_store {
        let _ = fs_store.list().await.map_err(|error| {
            format!("object_store_error: probe target ObjectFileStore: {error}")
        })?;
    }

    if !dry_run {
        // 1. Stream content-addressed blobs to ObjectFileStore FIRST, one blob at a time
        //    (idempotent by BLAKE3 ID; committing PG metadata before uploading blobs would cause 404s).
        if let Some(ref fs_store) = object_file_store {
            let _ = stream_blobs_to_object_store(archive, fs_store.as_ref()).await?;
        }

        // 2. Commit PostgreSQL tables, sequences, skills, and inline blobs atomically per DB.
        for (url, prepared_tables) in &prepared_by_url {
            let pool = &pools[url];
            let mut tx = pool
                .begin()
                .await
                .map_err(|error| format!("begin PostgreSQL import transaction: {error}"))?;
            sqlx::query("SET CONSTRAINTS ALL DEFERRED")
                .execute(&mut *tx)
                .await
                .map_err(|error| format!("defer PostgreSQL constraints: {error}"))?;

            for table in prepared_tables {
                if is_preseeded_migration_table(&table.entry.table) && table.entry.row_count > 0 {
                    let clear_sql = format!("DELETE FROM {}", quote_ident(&table.entry.table));
                    // Audited: verified `information_schema.columns` table name.
                    sqlx::query(sqlx::AssertSqlSafe(clear_sql))
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| {
                            format!("clear seed row in {}: {error}", table.entry.table)
                        })?;
                }
                if table.entry.row_count > 0 {
                    let col_list = table
                        .target_cols
                        .iter()
                        .map(|c| quote_ident(&c.name))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let placeholders = table
                        .target_cols
                        .iter()
                        .enumerate()
                        .map(|(idx, col)| pg_column_placeholder(idx + 1, col))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let conflict_clause = if is_trigger_populated_table(&table.entry.table) {
                        " ON CONFLICT DO NOTHING"
                    } else {
                        ""
                    };
                    let insert_sql = format!(
                        "INSERT INTO {} ({col_list}) VALUES ({placeholders}){conflict_clause}",
                        quote_ident(&table.entry.table)
                    );

                    // Stream rows through a bounded 64-row channel (constant memory).
                    let mut rx = archive.stream_table_rows(table.entry);
                    let mut row_idx = 0u64;
                    while let Some(row_res) = rx.recv().await {
                        let raw_row = row_res?;
                        row_idx += 1;
                        let mut typed = Vec::with_capacity(table.target_cols.len());
                        for (cell, col_info) in raw_row.iter().zip(&table.target_cols) {
                            typed.push(convert_cell_for_pg(cell, col_info).map_err(|error| {
                                format!(
                                    "type_conversion_failed: table {} row {row_idx} column {}: {error}",
                                    table.entry.table, col_info.name
                                )
                            })?);
                        }
                        // Audited: verified `information_schema` identifiers + typed SQL parameters.
                        let mut query = sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()));
                        for cell in &typed {
                            query = bind_pg_value(query, cell);
                        }
                        query.execute(&mut *tx).await.map_err(|error| {
                            format!("insert into {}: {error}", table.entry.table)
                        })?;
                    }
                }

                for identity_col in &table.identity_cols {
                    let quoted_table = quote_ident(&table.entry.table);
                    let quoted_col = quote_ident(identity_col);
                    // Audited: verified `information_schema` table & identity column identifiers.
                    let seq_sql = format!(
                        "SELECT CASE WHEN pg_get_serial_sequence($1, $2) IS NOT NULL THEN \
                         setval(pg_get_serial_sequence($1, $2), \
                                COALESCE((SELECT MAX({quoted_col}) FROM {quoted_table}), 1), \
                                (SELECT MAX({quoted_col}) IS NOT NULL FROM {quoted_table})) \
                         ELSE 0 END"
                    );
                    let _ = sqlx::query(sqlx::AssertSqlSafe(seq_sql))
                        .bind(&table.entry.table)
                        .bind(identity_col)
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| {
                            format!(
                                "advance sequence for {}.{}: {error}",
                                table.entry.table, identity_col
                            )
                        })?;
                }
            }

            if skill_target_url.as_deref() == Some(url.as_str()) {
                for skill in &archive.manifest.skills {
                    let body = archive.read_skill_body(skill)?;
                    sqlx::query(
                        "INSERT INTO skill_store_aggregate (workspace_id, id, data) VALUES ($1, $2, $3)",
                    )
                    .bind(&skill.workspace_id)
                    .bind(&skill.skill_id)
                    .bind(&body)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| {
                        format!(
                            "import skill {}/{} into PostgreSQL: {error}",
                            skill.workspace_id, skill.skill_id
                        )
                    })?;
                }
            }

            if pg_blob_target_url.as_deref() == Some(url.as_str()) {
                for blob in &archive.manifest.object_blobs {
                    let bytes = archive.read_object_blob(blob)?;
                    sqlx::query(
                        "INSERT INTO file_store_blob (id, bytes, size) VALUES ($1, $2, $3)",
                    )
                    .bind(&blob.blob_id)
                    .bind(bytes.as_slice())
                    .bind(bytes.len() as i64)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| {
                        format!(
                            "import blob {} into PostgreSQL file_store_blob: {error}",
                            blob.blob_id
                        )
                    })?;
                }
            }

            tx.commit()
                .await
                .map_err(|error| format!("commit PostgreSQL import transaction: {error}"))?;
        }
    }

    let seal_key_warning = archive.manifest.has_sealed_credentials;
    let uploaded_blobs = if object_file_store.is_some() {
        external_blob_count
    } else {
        archive.manifest.object_blobs.len()
    };

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "target": "postgres",
            "dry_run": dry_run,
            "databases": pools.len(),
            "tables": total_tables,
            "rows": total_rows,
            "skills": archive.manifest.skills.len(),
            "object_blobs": uploaded_blobs,
            "uses_object_file_store": object_file_store.is_some(),
            "platform_workspace_id": archive.manifest.platform_workspace_id,
            "seal_key_fingerprint": archive.manifest.seal_key_fingerprint,
            "seal_key_warning": seal_key_warning,
            "skipped_iam_tables": skipped_iam_tables,
        }))
        .map_err(|error| format!("encode import report: {error}"));
    }

    let action = if dry_run {
        "Dry-run validated PostgreSQL import (zero writes)"
    } else {
        "Imported portable snapshot into PostgreSQL"
    };
    let mut out = format!(
        "{action}\n  databases     : {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  object blobs  : {}{}\n  workspace id  : {}",
        pools.len(),
        total_tables,
        total_rows,
        archive.manifest.skills.len(),
        uploaded_blobs,
        if object_file_store.is_some() {
            " (via ObjectFileStore)"
        } else {
            ""
        },
        archive
            .manifest
            .platform_workspace_id
            .as_deref()
            .unwrap_or("(none)")
    );
    if seal_key_warning {
        out.push_str(&format!(
            "\n  WARNING       : imported sealed credentials; configure target control_seal_key_file matching fingerprint {}",
            archive
                .manifest
                .seal_key_fingerprint
                .as_deref()
                .unwrap_or("unknown")
        ));
    }
    if !skipped_iam_tables.is_empty() {
        out.push_str(&format!(
            "\n  skipped iam   : {} table(s) (target PostgreSQL schema does not own embedded SQLite IAM tables)",
            skipped_iam_tables.len()
        ));
    }
    Ok(out)
}

struct PreparedPgTable<'a> {
    entry: &'a ExportTableEntry,
    target_cols: Vec<PgColumnInfo>,
    identity_cols: Vec<String>,
}

fn locate_pg_table_url(
    domain_urls: &BTreeMap<String, String>,
    schemas: &BTreeMap<String, BTreeMap<String, BTreeMap<String, PgColumnInfo>>>,
    preferred_domain: &str,
    table_name: &str,
) -> Option<String> {
    if let Some(url) = domain_urls.get(preferred_domain)
        && schemas
            .get(url)
            .is_some_and(|schema| schema.contains_key(table_name))
    {
        return Some(url.clone());
    }
    schemas
        .iter()
        .find_map(|(url, schema)| schema.contains_key(table_name).then_some(url.clone()))
}

fn decode_file_store_blob_row(
    row: &[PortableValue],
    id_idx: usize,
    bytes_idx: usize,
) -> Result<(String, Vec<u8>), String> {
    let blob_id = match &row[id_idx] {
        PortableValue::Text { s } => s.clone(),
        other => {
            return Err(format!(
                "type_conversion_failed: file_store_blob.id expected text, got {other:?}"
            ));
        }
    };
    let bytes = match &row[bytes_idx] {
        PortableValue::Blob { b } => base64::engine::general_purpose::STANDARD
            .decode(b)
            .map_err(|error| {
                format!("type_conversion_failed: decode file_store_blob.bytes: {error}")
            })?,
        PortableValue::Text { s } => s.as_bytes().to_vec(),
        other => {
            return Err(format!(
                "type_conversion_failed: file_store_blob.bytes expected blob, got {other:?}"
            ));
        }
    };
    let computed = content_id(&bytes);
    if computed != blob_id {
        return Err(format!(
            "export_digest_mismatch: file_store_blob {blob_id} BLAKE3 digest mismatch (got {computed})"
        ));
    }
    Ok((blob_id, bytes))
}

/// Stream-verify all blobs destined for `ObjectFileStore` without retaining
/// them in memory, returning the distinct blob count (FM3).
async fn validate_blobs_for_object_store(archive: &VerifiedExportArchive) -> Result<usize, String> {
    let mut ids: BTreeSet<String> = archive
        .manifest
        .object_blobs
        .iter()
        .map(|b| b.blob_id.clone())
        .collect();
    if let Some(entry) = archive
        .manifest
        .tables
        .iter()
        .find(|e| e.table == "file_store_blob")
    {
        let id_idx = entry
            .columns
            .iter()
            .position(|c| c == "id")
            .ok_or_else(|| "file_store_blob export missing `id` column".to_owned())?;
        let bytes_idx = entry
            .columns
            .iter()
            .position(|c| c == "bytes")
            .ok_or_else(|| "file_store_blob export missing `bytes` column".to_owned())?;
        let mut rx = archive.stream_table_rows(entry);
        while let Some(row_res) = rx.recv().await {
            let row = row_res?;
            let (blob_id, _bytes) = decode_file_store_blob_row(&row, id_idx, bytes_idx)?;
            ids.insert(blob_id);
        }
    }
    Ok(ids.len())
}

/// Stream every blob from `object_blobs` and exported `file_store_blob` rows
/// into `ObjectFileStore`, holding at most one blob in memory at a time (FM3).
pub(super) async fn stream_blobs_to_object_store(
    archive: &VerifiedExportArchive,
    file_store: &dyn FileStore,
) -> Result<usize, String> {
    let mut uploaded: BTreeSet<String> = BTreeSet::new();
    for blob in &archive.manifest.object_blobs {
        let bytes = archive.read_object_blob(blob)?;
        let actual_id = file_store.put(&bytes).await.map_err(|error| {
            format!("object_store_error: upload blob {}: {error}", blob.blob_id)
        })?;
        if actual_id != blob.blob_id {
            return Err(format!(
                "export_digest_mismatch: ObjectFileStore content id {actual_id} != expected {}",
                blob.blob_id
            ));
        }
        uploaded.insert(actual_id);
    }
    if let Some(entry) = archive
        .manifest
        .tables
        .iter()
        .find(|e| e.table == "file_store_blob")
    {
        let id_idx = entry
            .columns
            .iter()
            .position(|c| c == "id")
            .ok_or_else(|| "file_store_blob export missing `id` column".to_owned())?;
        let bytes_idx = entry
            .columns
            .iter()
            .position(|c| c == "bytes")
            .ok_or_else(|| "file_store_blob export missing `bytes` column".to_owned())?;
        let mut rx = archive.stream_table_rows(entry);
        while let Some(row_res) = rx.recv().await {
            let row = row_res?;
            let (blob_id, bytes) = decode_file_store_blob_row(&row, id_idx, bytes_idx)?;
            if uploaded.contains(&blob_id) {
                continue;
            }
            let actual_id = file_store
                .put(&bytes)
                .await
                .map_err(|error| format!("object_store_error: upload blob {blob_id}: {error}"))?;
            if actual_id != blob_id {
                return Err(format!(
                    "export_digest_mismatch: ObjectFileStore content id {actual_id} != expected {blob_id}"
                ));
            }
            uploaded.insert(actual_id);
        }
    }
    Ok(uploaded.len())
}

/// FM5: Fail closed if exported `platform_workspace_id` conflicts with the
/// target PostgreSQL database's `awaken_installation_binding`.
pub(super) fn verify_pg_workspace_binding(
    export_workspace: Option<&str>,
    pg_bound_workspace: Option<&str>,
) -> Result<(), String> {
    if let (Some(expected), Some(actual)) = (export_workspace, pg_bound_workspace)
        && expected != actual
    {
        return Err(format!(
            "workspace_identity_mismatch: export belongs to workspace {expected:?}, but target PostgreSQL installation is bound to {actual:?}; initialize the target database with expected_platform_workspace_id = {expected:?}"
        ));
    }
    Ok(())
}

async fn read_pg_bound_workspace_id<'e, E>(executor: E) -> Result<Option<String>, String>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query(
        "SELECT platform_workspace_id FROM awaken_installation_binding ORDER BY singleton",
    )
    .fetch_all(executor)
    .await
    .map_err(|error| format!("read awaken_installation_binding: {error}"))?;
    if rows.len() > 1 {
        return Err(format!(
            "workspace_identity_mismatch: awaken_installation_binding has {} rows (expected <= 1)",
            rows.len()
        ));
    }
    rows.into_iter()
        .next()
        .map(|row| {
            row.try_get::<String, _>("platform_workspace_id")
                .map_err(|error| format!("decode platform_workspace_id: {error}"))
        })
        .transpose()
}

async fn close_pg_pools(pools: BTreeMap<String, sqlx::PgPool>) {
    for (_, pool) in pools {
        pool.close().await;
    }
}

async fn inspect_pg_schema<'e, E>(
    executor: E,
) -> Result<BTreeMap<String, BTreeMap<String, PgColumnInfo>>, String>
where
    E: sqlx::PgExecutor<'e>,
{
    let rows = sqlx::query(
        "SELECT table_name, column_name, data_type, udt_name, is_nullable, is_identity \
         FROM information_schema.columns \
         WHERE table_schema = current_schema() \
         ORDER BY table_name, ordinal_position",
    )
    .fetch_all(executor)
    .await
    .map_err(|error| format!("inspect PostgreSQL information_schema.columns: {error}"))?;

    let mut schema: BTreeMap<String, BTreeMap<String, PgColumnInfo>> = BTreeMap::new();
    for row in rows {
        let table: String = row
            .try_get("table_name")
            .map_err(|error| format!("decode table_name: {error}"))?;
        let name: String = row
            .try_get("column_name")
            .map_err(|error| format!("decode column_name: {error}"))?;
        let data_type: String = row
            .try_get("data_type")
            .map_err(|error| format!("decode data_type: {error}"))?;
        let udt_name: String = row
            .try_get("udt_name")
            .map_err(|error| format!("decode udt_name: {error}"))?;
        let is_nullable: String = row
            .try_get("is_nullable")
            .map_err(|error| format!("decode is_nullable: {error}"))?;
        let is_identity: String = row
            .try_get("is_identity")
            .map_err(|error| format!("decode is_identity: {error}"))?;
        schema.entry(table).or_default().insert(
            name.clone(),
            PgColumnInfo {
                name,
                data_type,
                udt_name,
                is_nullable: is_nullable.eq_ignore_ascii_case("YES"),
                is_identity: is_identity.eq_ignore_ascii_case("YES"),
            },
        );
    }
    Ok(schema)
}

async fn inspect_pg_foreign_keys(pool: &sqlx::PgPool) -> Result<Vec<(String, String)>, String> {
    let rows = sqlx::query(
        "SELECT tc.table_name AS child_table, ccu.table_name AS parent_table \
         FROM information_schema.table_constraints AS tc \
         JOIN information_schema.constraint_column_usage AS ccu \
           ON ccu.constraint_name = tc.constraint_name \
          AND ccu.table_schema = tc.table_schema \
         WHERE tc.constraint_type = 'FOREIGN KEY' \
           AND tc.table_schema = current_schema()",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| format!("inspect PostgreSQL foreign keys: {error}"))?;

    let mut edges = Vec::with_capacity(rows.len());
    for row in rows {
        let child: String = row
            .try_get("child_table")
            .map_err(|error| format!("decode child_table: {error}"))?;
        let parent: String = row
            .try_get("parent_table")
            .map_err(|error| format!("decode parent_table: {error}"))?;
        if child != parent {
            edges.push((child, parent));
        }
    }
    Ok(edges)
}

pub(super) fn topological_sort_tables(
    tables: &[String],
    fk_edges: &[(String, String)],
) -> Vec<String> {
    let table_set: BTreeSet<&str> = tables.iter().map(String::as_str).collect();
    let mut indegree: BTreeMap<&str, usize> = table_set.iter().map(|&t| (t, 0usize)).collect();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();

    for (child, parent) in fk_edges {
        let child_s = child.as_str();
        let parent_s = parent.as_str();
        if child_s != parent_s
            && table_set.contains(child_s)
            && table_set.contains(parent_s)
            && dependents.entry(parent_s).or_default().insert(child_s)
        {
            *indegree.entry(child_s).or_insert(0) += 1;
        }
    }

    let mut ready: VecDeque<&str> = indegree
        .iter()
        .filter_map(|(&t, &deg)| (deg == 0).then_some(t))
        .collect();
    let mut ordered = Vec::with_capacity(tables.len());
    let mut visited = BTreeSet::new();

    while let Some(node) = ready.pop_front() {
        if !visited.insert(node) {
            continue;
        }
        ordered.push(node.to_owned());
        if let Some(children) = dependents.get(node) {
            let mut newly_ready = Vec::new();
            for &child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        newly_ready.push(child);
                    }
                }
            }
            newly_ready.sort_unstable();
            for child in newly_ready {
                ready.push_back(child);
            }
        }
    }

    for &t in &table_set {
        if !visited.contains(t) {
            ordered.push(t.to_owned());
        }
    }
    ordered
}

pub(super) fn pg_column_placeholder(param_index: usize, col: &PgColumnInfo) -> String {
    match col.data_type.as_str() {
        "jsonb" => format!("${param_index}::jsonb"),
        "json" => format!("${param_index}::json"),
        "timestamp with time zone" => format!("${param_index}::timestamptz"),
        "timestamp without time zone" => format!("${param_index}::timestamp"),
        "uuid" => format!("${param_index}::uuid"),
        _ => match col.udt_name.as_str() {
            "jsonb" => format!("${param_index}::jsonb"),
            "json" => format!("${param_index}::json"),
            "timestamptz" => format!("${param_index}::timestamptz"),
            "timestamp" => format!("${param_index}::timestamp"),
            "uuid" => format!("${param_index}::uuid"),
            _ => format!("${param_index}"),
        },
    }
}

fn normalize_sqlite_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 19
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed.as_bytes()[10] == b' '
        && trimmed.as_bytes()[13] == b':'
        && trimmed.as_bytes()[16] == b':'
    {
        return format!("{}T{}Z", &trimmed[..10], &trimmed[11..]);
    }
    trimmed.to_owned()
}

pub(super) fn convert_cell_for_pg(
    value: &PortableValue,
    col: &PgColumnInfo,
) -> Result<TypedPgValue, String> {
    if matches!(value, PortableValue::Null) {
        if !col.is_nullable {
            return Err(format!("NULL value for NOT NULL column {:?}", col.name));
        }
        return Ok(match col.data_type.as_str() {
            "boolean" => TypedPgValue::Bool(None),
            "smallint" => TypedPgValue::Int16(None),
            "integer" => TypedPgValue::Int32(None),
            "bigint" => TypedPgValue::Int64(None),
            "real" => TypedPgValue::Float32(None),
            "double precision" => TypedPgValue::Float64(None),
            "bytea" => TypedPgValue::Bytes(None),
            _ => TypedPgValue::Text(None),
        });
    }

    match col.data_type.as_str() {
        "boolean" => {
            let parsed = match value {
                PortableValue::Int { i: 0 } => false,
                PortableValue::Int { i: 1 } => true,
                PortableValue::Text { s } if s.eq_ignore_ascii_case("true") || s == "1" => true,
                PortableValue::Text { s } if s.eq_ignore_ascii_case("false") || s == "0" => false,
                other => return Err(format!("cannot convert {other:?} to PostgreSQL boolean")),
            };
            Ok(TypedPgValue::Bool(Some(parsed)))
        }
        "smallint" => {
            let i = extract_i64(value, "smallint")?;
            let v = i16::try_from(i)
                .map_err(|_| format!("integer {i} out of range for PostgreSQL smallint"))?;
            Ok(TypedPgValue::Int16(Some(v)))
        }
        "integer" => {
            let i = extract_i64(value, "integer")?;
            let v = i32::try_from(i)
                .map_err(|_| format!("integer {i} out of range for PostgreSQL integer"))?;
            Ok(TypedPgValue::Int32(Some(v)))
        }
        "bigint" => Ok(TypedPgValue::Int64(Some(extract_i64(value, "bigint")?))),
        "real" => {
            let f = extract_f64(value, "real")?;
            #[allow(clippy::cast_possible_truncation)]
            Ok(TypedPgValue::Float32(Some(f as f32)))
        }
        "double precision" => Ok(TypedPgValue::Float64(Some(extract_f64(
            value,
            "double precision",
        )?))),
        "bytea" => {
            let bytes = match value {
                PortableValue::Blob { b } => base64::engine::general_purpose::STANDARD
                    .decode(b)
                    .map_err(|error| format!("decode base64 blob: {error}"))?,
                PortableValue::Text { s } => s.as_bytes().to_vec(),
                other => return Err(format!("cannot convert {other:?} to PostgreSQL bytea")),
            };
            Ok(TypedPgValue::Bytes(Some(bytes)))
        }
        "json" | "jsonb" => {
            let text = extract_text(value)?;
            let _: serde_json::Value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid JSON for {}: {error}", col.data_type))?;
            Ok(TypedPgValue::Text(Some(text)))
        }
        "timestamp with time zone" => {
            let text = extract_text(value)?;
            Ok(TypedPgValue::Text(Some(normalize_sqlite_timestamp(&text))))
        }
        _ => Ok(TypedPgValue::Text(Some(extract_text(value)?))),
    }
}

fn extract_i64(value: &PortableValue, target: &str) -> Result<i64, String> {
    match value {
        PortableValue::Int { i } => Ok(*i),
        PortableValue::Text { s } => s
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("cannot parse {s:?} as PostgreSQL {target}")),
        other => Err(format!("cannot convert {other:?} to PostgreSQL {target}")),
    }
}

fn extract_f64(value: &PortableValue, target: &str) -> Result<f64, String> {
    match value {
        PortableValue::Real { f } => Ok(*f),
        PortableValue::Int { i } => Ok(*i as f64),
        PortableValue::Text { s } => s
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("cannot parse {s:?} as PostgreSQL {target}")),
        other => Err(format!("cannot convert {other:?} to PostgreSQL {target}")),
    }
}

fn extract_text(value: &PortableValue) -> Result<String, String> {
    match value {
        PortableValue::Text { s } => Ok(s.clone()),
        PortableValue::Int { i } => Ok(i.to_string()),
        PortableValue::Real { f } => Ok(f.to_string()),
        PortableValue::Blob { b } => Ok(b.clone()),
        PortableValue::Null => Err("unexpected NULL value".to_owned()),
    }
}

fn bind_pg_value<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    value: &'q TypedPgValue,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match value {
        TypedPgValue::Bool(v) => query.bind(*v),
        TypedPgValue::Int16(v) => query.bind(*v),
        TypedPgValue::Int32(v) => query.bind(*v),
        TypedPgValue::Int64(v) => query.bind(*v),
        TypedPgValue::Float32(v) => query.bind(*v),
        TypedPgValue::Float64(v) => query.bind(*v),
        TypedPgValue::Bytes(v) => query.bind(v.as_deref()),
        TypedPgValue::Text(v) => query.bind(v.as_deref()),
    }
}
