// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Static owner: embedded SQLite opened-database identity (ADR-0087).
// @formal reason: Dynamic path: a paired owner may transfer its original transaction only when the
// @formal reason: observed main file, retained native identity and current filename agree. Independent
// @formal reason: memory/file databases stay distinct; replacement and journal aliases fail closed.
// @formal reason: Evidence: adjacent native identity tests and guarded admission conformance. This
// @formal reason: is a requirement classification, not a formal-proof claim.
//! An observation of the opened main database, never a caller-supplied identity.

use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

/// Which file a path names. On Unix this is the device and inode from `stat`,
/// read without opening the file: closing any descriptor on a file drops every
/// POSIX lock this process holds on it, including the locks SQLite's open
/// connections rely on. Another process could then checkpoint and delete the
/// WAL those connections keep writing to. The pool's own connection stays open
/// for the pool's lifetime, so the inode cannot be reused while it is observed.
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path)?;
    Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

/// Elsewhere locks belong to the handle that took them, so an opened handle
/// is a safe identity.
#[cfg(not(unix))]
type FileIdentity = same_file::Handle;

#[cfg(not(unix))]
fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    same_file::Handle::from_path(path)
}

/// What the original opened sources prove. Unknown never admits a second writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseRelation {
    Same,
    Different,
    Unknown,
}

pub(crate) enum DatabaseIdentity {
    File(DatabaseFile),
    PrivateMemory,
    UnknownMemory,
}

impl DatabaseIdentity {
    pub(crate) async fn observe(
        pool: &SqlitePool,
        private_memory: bool,
    ) -> Result<Self, sqlx::Error> {
        Ok(match DatabaseFile::observe(pool).await? {
            Some(file) => Self::File(file),
            None if private_memory => Self::PrivateMemory,
            None => Self::UnknownMemory,
        })
    }

    pub(crate) fn relation(
        &self,
        other: &Self,
        same_pool: bool,
    ) -> Result<DatabaseRelation, sqlx::Error> {
        // File clones must pass the same current-filename/native-handle check;
        // pool allocation alone cannot prove that the live pathname survived.
        match (self, other) {
            (Self::File(left), Self::File(right)) => Ok(if left.same_current_file(right)? {
                DatabaseRelation::Same
            } else {
                DatabaseRelation::Different
            }),
            (Self::File(file), _) | (_, Self::File(file)) => {
                file.validate_current()?;
                Ok(DatabaseRelation::Different)
            }
            _ if same_pool => Ok(DatabaseRelation::Same),
            (Self::UnknownMemory, Self::UnknownMemory) => Ok(DatabaseRelation::Unknown),
            _ => Ok(DatabaseRelation::Different),
        }
    }
}

pub(crate) struct DatabaseFile {
    path: PathBuf,
    opened: FileIdentity,
}

impl DatabaseFile {
    pub(crate) async fn observe(pool: &SqlitePool) -> Result<Option<Self>, sqlx::Error> {
        let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
            .fetch_all(pool)
            .await?;
        let filename = databases
            .into_iter()
            .find(|(_, name, _)| name == "main")
            .ok_or_else(|| sqlx::Error::Protocol("SQLite main database is absent".into()))?
            .2;
        // Memory has no main filename; only the actual opener may prove it private.
        if filename.is_empty() {
            return Ok(None);
        }
        let path = std::fs::canonicalize(filename)?;
        let opened = file_identity(&path)?;
        Ok(Some(Self { path, opened }))
    }

    fn validate_current(&self) -> Result<(), sqlx::Error> {
        // The retained identity detects a removed/replaced file without
        // opening it: closing a descriptor would drop SQLite's POSIX locks.
        if file_identity(&self.path)? != self.opened {
            return Err(sqlx::Error::Protocol(
                "SQLite database file was replaced".into(),
            ));
        }
        Ok(())
    }

    fn same_current_file(&self, other: &Self) -> Result<bool, sqlx::Error> {
        self.validate_current()?;
        other.validate_current()?;
        if self.opened == other.opened && self.path != other.path {
            return Err(sqlx::Error::Protocol(
                "SQLite database has distinct journal aliases".into(),
            ));
        }
        Ok(self.opened == other.opened)
    }
}

#[cfg(test)]
mod tests {
    use crate::{DatabaseRelation, EmbeddedSqlite};

    #[tokio::test]
    async fn identity_comes_from_opened_database_without_acquiring_its_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("process.db");
        let first = EmbeddedSqlite::file(&file).open().await.unwrap();
        let second = EmbeddedSqlite::file(&file).open().await.unwrap();
        let distinct = EmbeddedSqlite::file(directory.path().join("other.db"))
            .open()
            .await
            .unwrap();
        let tx = first.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert_eq!(
            first.database_relation(&first.clone()).unwrap(),
            DatabaseRelation::Same
        );
        assert_eq!(
            first.database_relation(&second).unwrap(),
            DatabaseRelation::Same
        );
        assert_eq!(
            first.database_relation(&distinct).unwrap(),
            DatabaseRelation::Different
        );
        tx.rollback().await.unwrap();
        let memory = EmbeddedSqlite::memory().open().await.unwrap();
        let other_memory = EmbeddedSqlite::memory().open().await.unwrap();
        assert_eq!(
            memory.database_relation(&memory.clone()).unwrap(),
            DatabaseRelation::Same
        );
        assert_eq!(
            memory.database_relation(&other_memory).unwrap(),
            DatabaseRelation::Different
        );
        assert_eq!(
            memory.database_relation(&first).unwrap(),
            DatabaseRelation::Different
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hard_link_alias_and_replaced_filename_do_not_prove_transaction_provenance() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("process.db");
        let first = EmbeddedSqlite::file(&file).open().await.unwrap();
        let alias = directory.path().join("alias.db");
        std::fs::hard_link(&file, &alias).unwrap();
        let aliased = EmbeddedSqlite::file(&alias).open().await.unwrap();
        assert!(first.database_relation(&aliased).is_err());
        // Keep the old file handles alive while replacing the directory entry.
        std::fs::rename(&file, directory.path().join("old.db")).unwrap();
        std::fs::write(&file, []).unwrap();
        assert!(first.database_relation(&first.clone()).is_err());
        assert!(first.database_relation(&aliased).is_err());
    }
    #[tokio::test]
    async fn database_relationship_uses_original_pool_and_observed_file_identity() {
        // I1 one pool clone -> Same. I2 two independent private memory opens,
        // including the reserved :memory: spelling -> Different. I3 a real file
        // opened via cwd-relative, absolute and lexical aliases -> Same;
        // I4 another file -> Different. No public identity or registry is added.
        let memory = EmbeddedSqlite::memory().open().await.unwrap();
        assert_eq!(
            memory.database_relation(&memory.clone()).unwrap(),
            DatabaseRelation::Same
        );
        let other = EmbeddedSqlite::memory().open().await.unwrap();
        assert_eq!(
            memory.database_relation(&other).unwrap(),
            DatabaseRelation::Different
        );
        let named = EmbeddedSqlite::file(":memory:").open().await.unwrap();
        let another = EmbeddedSqlite::file(":memory:").open().await.unwrap();
        assert_eq!(
            named.database_relation(&another).unwrap(),
            DatabaseRelation::Different
        );

        let files = tempfile::tempdir_in(".").unwrap();
        // TempDir returns an absolute path even for a relative parent. Use the
        // admitted directory's exact name below cwd without changing cwd.
        let relative = std::path::Path::new(".")
            .join(files.path().file_name().unwrap())
            .join("store.db");
        assert!(relative.is_relative(), "I3 actual cwd-relative input");
        let child = files.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let first = EmbeddedSqlite::file(relative).open().await.unwrap();
        let absolute = EmbeddedSqlite::file(files.path().join("store.db").canonicalize().unwrap())
            .open()
            .await
            .unwrap();
        assert_eq!(
            first.database_relation(&absolute).unwrap(),
            DatabaseRelation::Same,
            "I3 relative/absolute"
        );
        let alias = EmbeddedSqlite::file(child.join("../store.db"))
            .open()
            .await
            .unwrap();
        let different = EmbeddedSqlite::file(files.path().join("other.db"))
            .open()
            .await
            .unwrap();
        assert_eq!(
            first.database_relation(&alias).unwrap(),
            DatabaseRelation::Same
        );
        assert_eq!(
            first.database_relation(&different).unwrap(),
            DatabaseRelation::Different
        );
        assert_eq!(
            first.database_relation(&memory).unwrap(),
            DatabaseRelation::Different
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                files.path().join("store.db"),
                files.path().join("alias.db"),
            )
            .unwrap();
            let symbolic = EmbeddedSqlite::file(files.path().join("alias.db"))
                .open()
                .await
                .unwrap();
            assert_eq!(
                first.database_relation(&symbolic).unwrap(),
                DatabaseRelation::Same,
                "I3 symbolic alias"
            );
            // I8 same inode under another journal name is not a supported
            // hard-link WAL deployment; refuse to infer independent writers.
            std::fs::hard_link(files.path().join("store.db"), files.path().join("hard.db"))
                .unwrap();
            let hard = EmbeddedSqlite::file(files.path().join("hard.db"))
                .open()
                .await
                .unwrap();
            assert!(first.database_relation(&hard).is_err(), "I8 journal alias");
        }
    }

    #[tokio::test]
    async fn shared_uri_memory_is_unknown_across_pools_not_guessed_different() {
        // I5 SQLite URI memory can share actual contents across independent
        // pools, but has no main-file identity. The observed relation stays
        // Unknown (no second writer may be assumed safe); a clone is Same.
        // I6 ordinary private memory cannot be that URI-memory database.
        let files = tempfile::tempdir().unwrap();
        let named = format!(
            "file:{}?mode=memory&cache=shared",
            files.path().join("named").display()
        );
        for uri in ["file::memory:?cache=shared", named.as_str()] {
            let source = EmbeddedSqlite::file(uri);
            let first = source.open().await.unwrap();
            let second = source.open().await.unwrap();
            sqlx::query("CREATE TABLE relation_probe (value INTEGER)")
                .execute(&first)
                .await
                .unwrap();
            let observed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM relation_probe")
                .fetch_one(&second)
                .await
                .unwrap();
            assert_eq!(observed, 0, "I5 actual shared database");
            assert_eq!(
                first.database_relation(&second).unwrap(),
                DatabaseRelation::Unknown
            );
            assert_eq!(
                first.database_relation(&first.clone()).unwrap(),
                DatabaseRelation::Same
            );
            let private = EmbeddedSqlite::memory().open().await.unwrap();
            assert_eq!(
                first.database_relation(&private).unwrap(),
                DatabaseRelation::Different,
                "I6"
            );
            first.close().await;
            second.close().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_opener_observes_a_replaced_file_as_different() {
        // I7 another opener sees a replacement file, but the retained opener
        // fails current-path provenance, including comparison with its clone.
        // Preserve this historical leaf while refining its former Different
        // expectation to main's typed refusal. No continued IO or hard-link
        // WAL topology is admitted by this identity observation.
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("store.db");
        let first = EmbeddedSqlite::file(&path).open().await.unwrap();
        std::fs::rename(&path, files.path().join("previous.db")).unwrap();
        let replacement = EmbeddedSqlite::file(&path).open().await.unwrap();
        // The opener really sees the replacement, but the original handle's
        // pathname is stale: main's current-provenance rule refuses a transfer.
        assert!(first.database_relation(&replacement).is_err());
        assert!(first.database_relation(&first.clone()).is_err());
    }

    /// Set in the child process of the case below: it is the other process.
    #[cfg(unix)]
    const OTHER_PROCESS: &str = "AWAKEN_SQLITE_IDENTITY_OTHER_PROCESS";
    #[cfg(unix)]
    const HELD_DATABASE_CASE: &str =
        "identity::tests::identity_check_keeps_the_locks_that_hold_the_database_open";

    /// Another process asks SQLite for the whole database without waiting.
    /// While any connection of this process has it open, SQLite must refuse.
    #[cfg(unix)]
    fn another_process_is_refused_the_database(file: &std::path::Path, rule: &str) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", HELD_DATABASE_CASE, "--nocapture"])
            .env(OTHER_PROCESS, file)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "{rule}: the other process took the database: {status}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn identity_check_keeps_the_locks_that_hold_the_database_open() {
        // Causes: C1 this process holds a WAL database open through its pools;
        // C2 it asks whether two pools share that database; C3 another process
        // asks SQLite for exclusive access without waiting. Effect E1: C3 is
        // refused, and the WAL stays. R0 C1+C3 => E1 (control); R1 C1+C2+C3
        // => E1. Opening and closing a descriptor on the database file in C2
        // drops every POSIX lock this process holds on it: C3 is then granted
        // the database, and any other process that closes it checkpoints and
        // deletes the WAL our connections keep writing to, so their later
        // commits are invisible to every other process and lost if this one
        // dies.
        use sqlx::Connection as _;
        if let Some(file) = std::env::var_os(OTHER_PROCESS) {
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(file)
                .busy_timeout(std::time::Duration::ZERO)
                .locking_mode(sqlx::sqlite::SqliteLockingMode::Exclusive);
            let refusal = match sqlx::sqlite::SqliteConnection::connect_with(&options).await {
                Err(error) => error.to_string(),
                Ok(mut other) => match sqlx::query_scalar::<_, i64>("SELECT count(*) FROM fact")
                    .fetch_one(&mut other)
                    .await
                {
                    Err(error) => error.to_string(),
                    Ok(_) => panic!("another process was granted the open database"),
                },
            };
            assert!(refusal.contains("locked"), "{refusal}");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("process.db");
        let wal = directory.path().join("process.db-wal");
        let first = EmbeddedSqlite::file(&file).open().await.unwrap();
        let second = EmbeddedSqlite::file(&file).open().await.unwrap();
        sqlx::query("CREATE TABLE fact (id INTEGER)")
            .execute(&first)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fact VALUES (1)")
            .execute(&first)
            .await
            .unwrap();
        another_process_is_refused_the_database(&file, "R0");
        assert!(first.shares_database(&second).unwrap());
        another_process_is_refused_the_database(&file, "R1");
        assert!(wal.exists(), "R1 the WAL our connections write to stays");
    }
}
