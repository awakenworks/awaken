import { DatabaseSync } from 'node:sqlite';
import fs from 'node:fs';
import path from 'node:path';

const V2_STATE_DB_MAP = Object.freeze({
  'sessions.db': 'sessions.db',
  'environment_images.db': 'sessions.db',
  'dispatch.db': 'dispatch.db',
  'worker-registry.db': 'worker-registry.db',
  'iam.sqlite': 'iam.sqlite',
  'resources.db': 'resources.db',
  'files.db': 'resources.db',
  'memory_fs.db': 'resources.db',
  'captured_content.db': 'captured_content.db',
  'control.db': 'control.db',
  'catalog.db': 'control.db',
  'credential.db': 'control.db',
  'config.db': 'control.db',
  'admin.db': 'control.db',
  'data_subject.db': 'control.db',
  'environments.db': 'control.db',
});

function resolveDatabasePath(database) {
  if (fs.existsSync(database)) return database;
  const base = path.basename(database);
  const mapped = V2_STATE_DB_MAP[base] ?? base;
  const v2 = path.join(path.dirname(database), 'state', mapped);
  if (fs.existsSync(v2)) return v2;
  return database;
}

function withDatabase(database, readOnly, operation) {
  // E2E database-access cause graph:
  // C1 the scenario needs a deterministic retained-row boundary; C2 the file
  // exists; C3 a killed writer left WAL recovery work; C4 the operation is a
  // query. Query connections open read/write only long enough for SQLite's own
  // recovery, then enable query_only before executing caller SQL. This avoids
  // both creating a misleading missing DB and rejecting valid post-crash reads.
  //
  // | Rule | C2 exists | C3 recovery | C4 query | Result |
  // |---|---|---|---|---|
  // | D1 | F | any | T | fail without creating a DB |
  // | D2 | T | T/F | T | recover, then enforce query_only |
  // | D3 | any | any | F | normal writable operation |
  const resolved = resolveDatabasePath(database);
  if (readOnly && !fs.existsSync(resolved)) {
    throw new Error(`SQLite database does not exist: ${database}`);
  }
  const connection = new DatabaseSync(resolved);
  try {
    connection.exec('PRAGMA busy_timeout = 10000');
    if (readOnly) connection.exec('PRAGMA query_only = ON');
    return operation(connection);
  } finally {
    connection.close();
  }
}

export function sqliteExec(database, sql) {
  return withDatabase(database, false, (connection) => connection.exec(sql));
}

export function sqliteRows(database, sql, ...parameters) {
  return withDatabase(database, true, (connection) => connection.prepare(sql).all(...parameters));
}

export function sqliteRun(database, sql, ...parameters) {
  return withDatabase(database, false, (connection) => connection.prepare(sql).run(...parameters));
}

export function sqliteScalar(database, sql, ...parameters) {
  const row = sqliteRows(database, sql, ...parameters)[0];
  if (!row) return undefined;
  return Object.values(row)[0];
}

// Durable aggregates contain u64 lease sentinels that are outside JavaScript's
// safe integer range. Fault-injection and upgrade fixtures may edit one field,
// but they must round-trip every unrelated durable field byte-accurately. The
// reviver's source token is the authority for integer primitives; strings,
// decimals, and exponent notation retain normal JSON semantics.
export function parseDurableJson(json) {
  return JSON.parse(json, (_key, value, context) => {
    if (typeof value === 'number'
      && !Number.isSafeInteger(value)
      && /^-?\d+$/.test(context.source)) {
      return BigInt(context.source);
    }
    return value;
  });
}

export function stringifyDurableJson(value) {
  return JSON.stringify(value, (_key, field) => (
    typeof field === 'bigint' ? JSON.rawJSON(field.toString()) : field
  ));
}

function filesUnder(root) {
  const pending = [root];
  const found = [];
  while (pending.length > 0) {
    const current = pending.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const candidate = path.join(current, entry.name);
      if (entry.isDirectory()) pending.push(candidate);
      else if (entry.isFile()) found.push(candidate);
    }
  }
  return found.sort();
}

export function sqliteDatabaseForThread(root, threadId, table) {
  const allowedTables = new Set([
    'runtime_message', 'runtime_run_record', 'runtime_state_command', 'runtime_waiting',
  ]);
  if (!allowedTables.has(table)) throw new Error(`unsupported runtime thread table: ${table}`);
  const files = filesUnder(root);
  const matches = files
    .filter((candidate) => candidate.endsWith('.db'))
    .filter((candidate) => {
      const present = sqliteRows(
        candidate,
        "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ?",
        table,
      )[0];
      if (Number(present?.present) !== 1) return false;
      const row = table === 'runtime_waiting'
        ? sqliteRows(
            candidate,
            `SELECT COUNT(*) AS count
             FROM runtime_waiting AS waiting
             JOIN runtime_run_record AS run ON run.run_id = waiting.run_id
             WHERE run.thread_id = ?`,
            threadId,
          )[0]
        : sqliteRows(
            candidate,
            `SELECT COUNT(*) AS count FROM ${table} WHERE thread_id = ?`,
            threadId,
          )[0];
      return Number(row?.count) > 0;
    });
  if (matches.length !== 1) {
    throw new Error(
      `thread must have one ${table} SQLite boundary; thread=${threadId} matches=${JSON.stringify(matches)} files=${JSON.stringify(files.map((candidate) => path.relative(root, candidate)))}`,
    );
  }
  return matches[0];
}
