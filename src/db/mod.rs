pub mod readonly;

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::error::{Result, VaultError};

pub use readonly::{
    DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_QUERY_LIMIT, DEFAULT_QUERY_TIMEOUT_MS, MAX_QUERY_LIMIT,
    QueryOptions, QueryResult, execute_readonly_query, execute_readonly_query_with_options,
};

/// Embedded SQLite DDL, FTS5 triggers, and views.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// The schema version this binary writes and reads (`PRAGMA user_version`).
///
/// - `0`: the schema before per-Source sanitization.
/// - `1`: `sources.safety_level`, the `pages` safety columns, and their `v_sources` counts.
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

/// Columns migration `0 → 1` adds to a v0 vault, as `(table, column, definition)`. Each
/// definition matches its column in `schema.sql` (a unit test compares `PRAGMA table_info`
/// of a migrated vault with a brand-new one).
const V1_COLUMNS: [(&str, &str, &str); 6] = [
    (
        "sources",
        "safety_level",
        "TEXT NOT NULL DEFAULT 'low' CHECK (safety_level IN ('none', 'low', 'medium', 'high'))",
    ),
    (
        "pages",
        "applied_md_level",
        "TEXT NOT NULL DEFAULT 'none' CHECK (applied_md_level IN ('none', 'low', 'medium', 'high'))",
    ),
    (
        "pages",
        "applied_html_level",
        "TEXT CHECK (applied_html_level IS NULL OR applied_html_level IN ('none', 'low', 'medium', 'high'))",
    ),
    ("pages", "sanitizer_version", "INTEGER NOT NULL DEFAULT 0"),
    ("pages", "stripped_count", "INTEGER NOT NULL DEFAULT 0"),
    ("pages", "safety_rule_counts", "TEXT"),
];

/// Open a read-write SQLite connection at `path`, applying WAL pragmas and initializing the schema.
pub fn open_rw_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let mut conn = Connection::open(path)?;
    apply_rw_pragmas(&conn)?;
    init_db(&mut conn)?;
    Ok(conn)
}

/// Apply standard read-write pragmas (`busy_timeout`, `WAL`, `NORMAL`, `foreign_keys`).
///
/// `busy_timeout` comes first so switching a brand-new file to WAL waits for a racing
/// process instead of failing with `SQLITE_BUSY`.
pub fn apply_rw_pragmas(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

/// Bring the vault's schema to [`CURRENT_SCHEMA_VERSION`].
///
/// A current vault returns at once, without a write lock. An older one (brand-new or v0)
/// is created or migrated in one `BEGIN IMMEDIATE` transaction, which re-reads the version
/// so a process that lost the race to migrate does nothing. A vault newer than this binary
/// is refused with [`VaultError::Config`].
pub fn init_db(conn: &mut Connection) -> Result<()> {
    let version = schema_version(conn)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(newer_vault_error(version));
    }
    if version == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = schema_version(&tx)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(newer_vault_error(version));
    }
    if version == CURRENT_SCHEMA_VERSION {
        // Another process migrated while this one waited for the lock.
        tx.commit()?;
        return Ok(());
    }

    let existing_vault = tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sources'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();

    if existing_vault {
        // Columns before SCHEMA_SQL: it recreates v_sources, which reads them.
        add_missing_v1_columns(&tx)?;
        tx.execute_batch(SCHEMA_SQL)?;
        tx.execute_batch(
            "UPDATE sources SET safety_level = 'medium' WHERE kind = 'web';
             UPDATE pages SET applied_html_level = 'none'
             WHERE source_id IN (SELECT id FROM sources WHERE kind = 'web');",
        )?;
    } else {
        tx.execute_batch(SCHEMA_SQL)?;
    }
    tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Refuse a vault whose schema is not [`CURRENT_SCHEMA_VERSION`], for paths that only read
/// (and so cannot migrate). An older vault names the command that upgrades it.
pub fn check_schema_version(conn: &Connection) -> Result<()> {
    let version = schema_version(conn)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(newer_vault_error(version));
    }
    if version < CURRENT_SCHEMA_VERSION {
        return Err(VaultError::Config(format!(
            "the vault schema is version {version}, older than this citadel's version \
             {CURRENT_SCHEMA_VERSION}; run `citadel sync --all` (or open `citadel ui`) once \
             to upgrade it"
        )));
    }
    Ok(())
}

fn schema_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn newer_vault_error(version: i64) -> VaultError {
    VaultError::Config(format!(
        "the vault schema is version {version}, newer than this citadel supports \
         ({CURRENT_SCHEMA_VERSION}); update citadel with `citadel update`"
    ))
}

/// `ALTER TABLE ... ADD COLUMN` each v1 column the table does not have yet.
fn add_missing_v1_columns(conn: &Connection) -> Result<()> {
    for (table, column, definition) in V1_COLUMNS {
        if !has_column(conn, table, column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {definition};"
            ))?;
        }
    }
    Ok(())
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?;
    Ok(stmt.exists([table, column])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::VaultError;
    use tempfile::tempdir;

    /// The exact schema every vault had before migration `0 → 1` (`user_version = 0`).
    const SCHEMA_V0_SQL: &str = include_str!("testdata/schema_v0.sql");

    /// A v0 vault holding one web Source and one local Source, each with a Page (the web
    /// Source also has an empty error Page).
    fn v0_vault(dir: &Path) -> std::path::PathBuf {
        let db_path = dir.join("vault.db");
        let conn = Connection::open(&db_path).expect("open v0 vault");
        // Every v0 vault is already in WAL mode: `open_rw_db` has always set it.
        conn.execute_batch("PRAGMA journal_mode = WAL;")
            .expect("v0 vault in WAL mode");
        conn.execute_batch(SCHEMA_V0_SQL).expect("apply v0 schema");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES
                 (1, 'web-docs', 'web', 'https://docs.example.com/'),
                 (2, 'notes', 'local', '/tmp/notes');
             INSERT INTO pages (id, source_id, uri, title, content_md, content_hash, status) VALUES
                 (10, 1, 'https://docs.example.com/guide', 'Guide', 'Install uniqueguide.', 'h1', 'active'),
                 (11, 1, 'https://docs.example.com/gone', 'Gone', '', 'h0', 'error'),
                 (20, 2, 'notes.md', 'Notes', 'Local notes.', 'h2', 'active');",
        )
        .expect("seed v0 vault");
        db_path
    }

    fn user_version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("read user_version")
    }

    type ColumnInfo = (i64, String, String, i64, Option<String>, i64);

    fn table_info(conn: &Connection, table: &str) -> Vec<ColumnInfo> {
        conn.prepare(&format!("PRAGMA table_info({table})"))
            .expect("prepare table_info")
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .expect("query table_info")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect table_info")
    }

    fn source_level(conn: &Connection, id: i64) -> String {
        conn.query_row(
            "SELECT safety_level FROM sources WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("read safety_level")
    }

    fn page_html_level(conn: &Connection, id: i64) -> Option<String> {
        conn.query_row(
            "SELECT applied_html_level FROM pages WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("read applied_html_level")
    }

    fn pending_and_strips(conn: &Connection, id: i64) -> (String, i64, i64) {
        conn.query_row(
            "SELECT safety_level, pending_resync_pages, pages_with_strips FROM v_sources WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read v_sources safety columns")
    }

    #[test]
    fn brand_new_vault_starts_at_the_current_schema_version_without_backfill() {
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db");
        assert_eq!(user_version(&conn), CURRENT_SCHEMA_VERSION);

        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin) VALUES
                 (1, 'web-docs', 'web', 'https://docs.example.com/');
             INSERT INTO pages (id, source_id, uri, content_md, content_hash) VALUES
                 (10, 1, 'https://docs.example.com/guide', 'Body', 'h1');",
        )
        .expect("insert rows");
        // Column defaults, not a backfill: a new web row still reads the SQL defaults.
        assert_eq!(source_level(&conn, 1), "low");
        assert_eq!(page_html_level(&conn, 10), None);
        let (md_level, sanitizer_version, stripped, rule_counts): (
            String,
            i64,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT applied_md_level, sanitizer_version, stripped_count, safety_rule_counts
                 FROM pages WHERE id = 10",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("read page safety columns");
        assert_eq!(
            (md_level.as_str(), sanitizer_version, stripped),
            ("none", 0, 0)
        );
        assert_eq!(rule_counts, None);
    }

    #[test]
    fn safety_columns_reject_unknown_levels() {
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db");
        let bad_source = conn.execute(
            "INSERT INTO sources (name, kind, origin, safety_level) VALUES ('x', 'local', '/x', 'max')",
            [],
        );
        assert!(bad_source.is_err(), "sources.safety_level must be CHECKed");
        conn.execute(
            "INSERT INTO sources (id, name, kind, origin) VALUES (1, 'x', 'local', '/x')",
            [],
        )
        .expect("insert source");
        for column in ["applied_md_level", "applied_html_level"] {
            let bad_page = conn.execute(
                &format!(
                    "INSERT INTO pages (source_id, uri, content_md, content_hash, {column})
                     VALUES (1, 'a.md', 'b', 'h', 'max')"
                ),
                [],
            );
            assert!(bad_page.is_err(), "pages.{column} must be CHECKed");
        }
    }

    #[test]
    fn migrates_a_v0_vault_and_backfills_web_rows_only() {
        let dir = tempdir().expect("tempdir");
        let db_path = v0_vault(dir.path());

        let conn = open_rw_db(&db_path).expect("migrating open_rw_db");
        assert_eq!(user_version(&conn), CURRENT_SCHEMA_VERSION);

        assert_eq!(source_level(&conn, 1), "medium");
        assert_eq!(source_level(&conn, 2), "low");
        assert_eq!(page_html_level(&conn, 10).as_deref(), Some("none"));
        assert_eq!(page_html_level(&conn, 11).as_deref(), Some("none"));
        assert_eq!(page_html_level(&conn, 20), None);

        // Every stored Page was written before sanitization existed: all pending a resync,
        // except the empty error Page, which has no content to resanitize.
        assert_eq!(pending_and_strips(&conn, 1), ("medium".to_string(), 1, 0));
        assert_eq!(pending_and_strips(&conn, 2), ("low".to_string(), 1, 0));

        // FTS rows written before the migration still match.
        let hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'uniqueguide'",
                [],
                |row| row.get(0),
            )
            .expect("fts query");
        assert_eq!(hits, 1);

        // The migrated tables match a brand-new vault column for column.
        let fresh = open_rw_db(&dir.path().join("fresh.db")).expect("fresh vault");
        for table in ["sources", "pages"] {
            assert_eq!(
                table_info(&conn, table),
                table_info(&fresh, table),
                "{table}"
            );
        }
        // The migrated CHECK constraints hold too.
        assert!(
            conn.execute("UPDATE sources SET safety_level = 'max' WHERE id = 1", [])
                .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE pages SET applied_html_level = 'max' WHERE id = 10",
                []
            )
            .is_err()
        );
    }

    #[test]
    fn migration_recreates_v_sources_with_the_safety_counts() {
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&v0_vault(dir.path())).expect("migrate");
        // A resynced web Page at the current level and version is no longer pending.
        conn.execute(
            "UPDATE pages SET applied_md_level = 'medium', applied_html_level = 'medium',
                              sanitizer_version = 1, stripped_count = 3 WHERE id = 10",
            [],
        )
        .expect("mark page resynced");
        assert_eq!(pending_and_strips(&conn, 1), ("medium".to_string(), 0, 1));

        // A stale sanitizer version is pending again; a web Page with no HTML level is too.
        conn.execute("UPDATE pages SET sanitizer_version = 0 WHERE id = 10", [])
            .expect("stale sanitizer");
        assert_eq!(pending_and_strips(&conn, 1).1, 1);
        conn.execute(
            "UPDATE pages SET sanitizer_version = 1, applied_html_level = NULL WHERE id = 10",
            [],
        )
        .expect("drop html level");
        assert_eq!(pending_and_strips(&conn, 1).1, 1);

        // A local Page needs no HTML level; at level `none` the sanitizer version is moot.
        conn.execute("UPDATE sources SET safety_level = 'none' WHERE id = 2", [])
            .expect("local none");
        assert_eq!(pending_and_strips(&conn, 2).1, 0);
    }

    #[test]
    fn v_sources_pending_matches_the_safety_stamp() {
        use crate::ingest::safety::stamp::tests::{KINDS, LEVELS, all_stamps};
        let dir = tempdir().expect("tempdir");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("vault");
        let stamps = all_stamps();
        let mut source_id = 0_i64;
        for level in LEVELS {
            for kind in KINDS {
                source_id += 1;
                conn.execute(
                    "INSERT INTO sources (id, name, kind, origin, safety_level)
                     VALUES (?1, ?2, ?3, ?2, ?4)",
                    rusqlite::params![source_id, format!("s{source_id}"), kind.as_str(), level],
                )
                .expect("source");
                for (i, stamp) in stamps.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO pages (source_id, uri, title, content_md, content_hash,
                                            word_count, applied_md_level, applied_html_level,
                                            sanitizer_version)
                         VALUES (?1, ?2, '', 'x', 'h', 1, ?3, ?4, ?5)",
                        rusqlite::params![
                            source_id,
                            format!("p{i}"),
                            stamp.md,
                            stamp.html,
                            stamp.version
                        ],
                    )
                    .expect("page");
                }
                let expected = stamps.iter().filter(|s| s.pending(level, kind)).count();
                let counted: i64 = conn
                    .query_row(
                        "SELECT pending_resync_pages FROM v_sources WHERE id = ?1",
                        [source_id],
                        |row| row.get(0),
                    )
                    .expect("v_sources");
                assert_eq!(
                    usize::try_from(counted).expect("count"),
                    expected,
                    "v_sources disagrees with SafetyStamp::pending at {level}/{kind:?}: \
                     keep schema.sql (and its SANITIZER_VERSION literal) in step"
                );
            }
        }
    }

    #[test]
    fn schema_sql_has_no_migration_or_transaction_statements() {
        let upper = SCHEMA_SQL.to_ascii_uppercase();
        for banned in [
            "ALTER TABLE",
            "PRAGMA",
            "COMMIT",
            "BEGIN TRANSACTION",
            "BEGIN IMMEDIATE",
            "BEGIN EXCLUSIVE",
            "BEGIN DEFERRED",
            "BEGIN;",
        ] {
            assert!(
                !upper.contains(banned),
                "schema.sql must not contain `{banned}`"
            );
        }
    }

    #[test]
    fn concurrent_startups_migrate_a_v0_vault_once() {
        let dir = tempdir().expect("tempdir");
        let db_path = v0_vault(dir.path());
        assert_concurrent_opens_succeed(&db_path);
        let conn = open_rw_db(&db_path).expect("reopen");
        assert_eq!(user_version(&conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(source_level(&conn, 1), "medium");
        let safety_columns = table_info(&conn, "sources")
            .into_iter()
            .filter(|col| col.1 == "safety_level")
            .count();
        assert_eq!(safety_columns, 1);
    }

    #[test]
    fn concurrent_startups_create_a_brand_new_vault_once() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("vault.db");
        // An empty file already in WAL mode: the race under test is creating the schema.
        // (Several processes switching one brand-new file to WAL at once can still get
        // SQLITE_BUSY from `PRAGMA journal_mode`, which skips the busy handler.)
        Connection::open(&db_path)
            .and_then(|conn| conn.execute_batch("PRAGMA journal_mode = WAL;"))
            .expect("empty WAL vault");
        assert_concurrent_opens_succeed(&db_path);
        let conn = open_rw_db(&db_path).expect("reopen");
        assert_eq!(user_version(&conn), CURRENT_SCHEMA_VERSION);
    }

    fn assert_concurrent_opens_succeed(db_path: &Path) {
        const OPENERS: usize = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(OPENERS));
        let handles: Vec<_> = (0..OPENERS)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                let path = db_path.to_path_buf();
                std::thread::spawn(move || {
                    barrier.wait();
                    open_rw_db(&path).map(|_| ())
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .expect("opener thread panicked")
                .expect("every concurrent open must succeed");
        }
    }

    #[test]
    fn init_db_on_a_current_vault_takes_no_write_lock() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("vault.db");
        drop(open_rw_db(&db_path).expect("create vault"));

        let writer = Connection::open(&db_path).expect("writer");
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold the write lock");

        let mut other = Connection::open(&db_path).expect("other");
        other
            .busy_timeout(std::time::Duration::ZERO)
            .expect("no busy wait");
        init_db(&mut other).expect("the fast path must not wait for the write lock");
        writer.execute_batch("ROLLBACK").expect("release");
    }

    #[test]
    fn newer_vault_is_refused_by_init_and_by_the_version_check() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("vault.db");
        {
            let conn = open_rw_db(&db_path).expect("create vault");
            conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
                .expect("bump user_version");
        }
        let err = open_rw_db(&db_path).expect_err("a newer vault must be refused");
        let VaultError::Config(message) = err else {
            panic!("expected Config, got {err:?}");
        };
        assert!(message.contains("newer"), "{message}");

        let conn = Connection::open(&db_path).expect("open");
        let VaultError::Config(check) = check_schema_version(&conn).expect_err("newer") else {
            panic!("expected Config");
        };
        assert!(check.contains("newer"), "{check}");
        assert!(!check.contains("citadel sync --all"), "{check}");
    }

    #[test]
    fn version_check_names_the_upgrade_command_for_an_older_vault() {
        let dir = tempdir().expect("tempdir");
        let db_path = v0_vault(dir.path());
        let conn = Connection::open(&db_path).expect("open");
        let VaultError::Config(message) = check_schema_version(&conn).expect_err("older") else {
            panic!("expected Config");
        };
        assert!(message.contains("citadel sync --all"), "{message}");
        drop(conn);

        let migrated = open_rw_db(&db_path).expect("migrate");
        check_schema_version(&migrated).expect("a current vault passes");
    }

    #[test]
    fn opens_db_in_wal_mode_with_foreign_keys() {
        let dir = tempdir().expect("tempdir should succeed");
        let db_path = dir.path().join("nested").join("vault.db");

        let conn = open_rw_db(&db_path).expect("open_rw_db should succeed");
        assert!(db_path.exists());

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .expect("PRAGMA journal_mode should return a value");
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous;", [], |row| row.get(0))
            .expect("PRAGMA synchronous should return a value");
        assert_eq!(synchronous, 1);

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
            .expect("PRAGMA foreign_keys should return a value");
        assert_eq!(foreign_keys, 1);

        let busy_timeout: i64 = conn
            .query_row("PRAGMA busy_timeout;", [], |row| row.get(0))
            .expect("PRAGMA busy_timeout should return a value");
        assert_eq!(busy_timeout, 5000);

        // Foreign keys must actively reject orphan page inserts.
        let err = conn
            .execute(
                "INSERT INTO pages (source_id, uri, title, content_md, content_hash)
                 VALUES (999, 'missing.md', 'Missing', 'Body', 'abc')",
                [],
            )
            .expect_err("inserting page with invalid source_id should fail");
        assert!(matches!(err, rusqlite::Error::SqliteFailure(_, _)));
    }

    #[test]
    fn migrations_are_idempotent() {
        let dir = tempdir().expect("tempdir should succeed");
        let db_path = dir.path().join("vault.db");

        let mut conn = open_rw_db(&db_path).expect("initial open_rw_db should succeed");
        conn.execute(
            "INSERT INTO sources (name, kind, origin) VALUES ('rust-docs', 'local', '/tmp/rust-docs')",
            [],
        )
        .expect("insert source should succeed");

        init_db(&mut conn).expect("second init_db call should succeed");
        drop(conn);

        let reopened = open_rw_db(&db_path).expect("reopening existing db should succeed");
        let count: i64 = reopened
            .query_row(
                "SELECT COUNT(*) FROM sources WHERE name = 'rust-docs'",
                [],
                |row| row.get(0),
            )
            .expect("query sources should succeed");
        assert_eq!(count, 1);

        let expected_objects = [
            ("table", "sources"),
            ("table", "pages"),
            ("table", "sections"),
            ("table", "page_revisions"),
            ("table", "sync_runs"),
            ("table", "pages_fts"),
            ("table", "sections_fts"),
            ("index", "idx_pages_source_status"),
            ("index", "idx_sections_page"),
            ("index", "idx_sections_source"),
            ("index", "idx_sync_runs_source"),
            ("trigger", "pages_ai"),
            ("trigger", "pages_ad"),
            ("trigger", "pages_au"),
            ("trigger", "sections_ai"),
            ("trigger", "sections_ad"),
            ("trigger", "sections_au"),
            ("view", "v_sources"),
            ("view", "v_recent_changes"),
        ];

        for (obj_type, obj_name) in expected_objects {
            let exists: i64 = reopened
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
                    [obj_type, obj_name],
                    |row| row.get(0),
                )
                .expect("query sqlite_master should succeed");
            assert_eq!(exists, 1, "missing {obj_type} `{obj_name}`");
        }
    }

    #[test]
    fn pages_fts_trigger_tracks_insert_update_delete() {
        let dir = tempdir().expect("tempdir should succeed");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db should succeed");

        conn.execute(
            "INSERT INTO sources (name, kind, origin) VALUES ('docs', 'local', '/tmp/docs')",
            [],
        )
        .expect("insert source");
        let source_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count)
             VALUES (?1, 'wal.md', 'SQLite WAL Internals', 'Write-ahead logging enables concurrent readers.', 'h1', 5)",
            [source_id],
        )
        .expect("insert page 1");
        let page1_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count)
             VALUES (?1, 'async.md', 'Rust Async', 'Tokio runtime schedules tasks efficiently.', 'h2', 5)",
            [source_id],
        )
        .expect("insert page 2");
        let page2_id = conn.last_insert_rowid();

        let matches_concurrent: Vec<i64> = conn
            .prepare("SELECT rowid FROM pages_fts WHERE pages_fts MATCH 'concurrent'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(matches_concurrent, vec![page1_id]);

        // Porter stemming check: 'schedule' matches 'schedules'
        let matches_schedule: Vec<i64> = conn
            .prepare("SELECT rowid FROM pages_fts WHERE pages_fts MATCH 'schedule'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(matches_schedule, vec![page2_id]);

        // Update page 1 FTS-indexed columns
        conn.execute(
            "UPDATE pages SET title = 'SQLite B-Tree', content_md = 'Balanced trees store index keys.' WHERE id = ?1",
            [page1_id],
        )
        .expect("update page 1");

        let old_term_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'concurrent'",
                [],
                |row| row.get(0),
            )
            .expect("count old term");
        assert_eq!(old_term_count, 0);

        let new_term_ids: Vec<i64> = conn
            .prepare("SELECT rowid FROM pages_fts WHERE pages_fts MATCH 'balanced'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(new_term_ids, vec![page1_id]);

        // Update non-FTS column on page 1
        conn.execute(
            "UPDATE pages SET status = 'stale', last_checked_at = '2026-11-21T00:00:00Z' WHERE id = ?1",
            [page1_id],
        )
        .expect("update non-FTS column");

        let still_matches: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'balanced'",
                [],
                |row| row.get(0),
            )
            .expect("count after metadata update");
        assert_eq!(still_matches, 1);

        // Upsert via ON CONFLICT DO UPDATE should also fire AFTER UPDATE trigger
        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count)
             VALUES (?1, 'wal.md', 'SQLite Upsert', 'Upserted content tokenupsert.', 'h1b', 3)
             ON CONFLICT(source_id, uri) DO UPDATE SET
                title = excluded.title,
                content_md = excluded.content_md,
                content_hash = excluded.content_hash,
                word_count = excluded.word_count",
            [source_id],
        )
        .expect("upsert page 1");

        let upserted_ids: Vec<i64> = conn
            .prepare("SELECT rowid FROM pages_fts WHERE pages_fts MATCH 'tokenupsert'")
            .expect("prepare upsert query")
            .query_map([], |row| row.get(0))
            .expect("query upsert")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect upsert");
        assert_eq!(upserted_ids, vec![page1_id]);

        // Delete page 1
        conn.execute("DELETE FROM pages WHERE id = ?1", [page1_id])
            .expect("delete page 1");

        let deleted_term_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'tokenupsert'",
                [],
                |row| row.get(0),
            )
            .expect("count deleted term");
        assert_eq!(deleted_term_count, 0);

        let remaining_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'schedule'",
                [],
                |row| row.get(0),
            )
            .expect("count remaining term");
        assert_eq!(remaining_count, 1);

        conn.execute(
            "INSERT INTO pages_fts(pages_fts) VALUES('integrity-check')",
            [],
        )
        .expect("pages_fts integrity-check should pass");
    }

    #[test]
    fn sections_fts_trigger_tracks_insert_update_delete() {
        let dir = tempdir().expect("tempdir should succeed");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db should succeed");

        conn.execute(
            "INSERT INTO sources (name, kind, origin) VALUES ('docs', 'local', '/tmp/docs')",
            [],
        )
        .expect("insert source");
        let source_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count)
             VALUES (?1, 'guide.md', 'Guide', 'Body', 'h1', 1)",
            [source_id],
        )
        .expect("insert page");
        let page_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO sections (page_id, source_id, ordinal, heading, heading_path, level, content_md, word_count)
             VALUES (?1, ?2, 0, 'CDC', 'Ingestion > CDC', 2, 'Change data capture streams commits.', 5)",
            [page_id, source_id],
        )
        .expect("insert section 1");
        let sec1_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO sections (page_id, source_id, ordinal, heading, heading_path, level, content_md, word_count)
             VALUES (?1, ?2, 1, 'Snapshots', 'Ingestion > Snapshots', 2, 'Periodic point-in-time backups.', 4)",
            [page_id, source_id],
        )
        .expect("insert section 2");
        let sec2_id = conn.last_insert_rowid();

        let matches_heading: Vec<i64> = conn
            .prepare("SELECT rowid FROM sections_fts WHERE sections_fts MATCH 'heading_path:CDC'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(matches_heading, vec![sec1_id]);

        // Update section 1
        conn.execute(
            "UPDATE sections SET heading = 'WAL', heading_path = 'Replication > WAL', content_md = 'Logical replication streams frames.' WHERE id = ?1",
            [sec1_id],
        )
        .expect("update section 1");

        let old_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'capture'",
                [],
                |row| row.get(0),
            )
            .expect("count old section term");
        assert_eq!(old_count, 0);

        let new_ids: Vec<i64> = conn
            .prepare("SELECT rowid FROM sections_fts WHERE sections_fts MATCH 'replication'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(new_ids, vec![sec1_id]);

        // Delete section 1
        conn.execute("DELETE FROM sections WHERE id = ?1", [sec1_id])
            .expect("delete section 1");

        let deleted_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'replication'",
                [],
                |row| row.get(0),
            )
            .expect("count deleted section term");
        assert_eq!(deleted_count, 0);

        let sec2_ids: Vec<i64> = conn
            .prepare("SELECT rowid FROM sections_fts WHERE sections_fts MATCH 'backup'")
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(sec2_ids, vec![sec2_id]);

        conn.execute(
            "INSERT INTO sections_fts(sections_fts) VALUES('integrity-check')",
            [],
        )
        .expect("sections_fts integrity-check should pass");
    }

    #[test]
    fn v_sources_and_v_recent_changes_return_accurate_counts() {
        let dir = tempdir().expect("tempdir should succeed");
        let conn = open_rw_db(&dir.path().join("vault.db")).expect("open_rw_db should succeed");

        conn.execute(
            "INSERT INTO sources (name, kind, origin, tags, status)
             VALUES ('rust-docs', 'web', 'https://doc.rust-lang.org', '[\"rust\"]', 'ok')",
            [],
        )
        .expect("insert source 1");
        let src1_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO sources (name, kind, origin)
             VALUES ('empty-docs', 'local', '/tmp/empty-docs')",
            [],
        )
        .expect("insert source 2");
        let src2_id = conn.last_insert_rowid();

        // Insert pages across active / stale / error states for source 1
        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count, status)
             VALUES (?1, 'intro.md', 'Intro', 'Alpha uniquealpha', 'h1', 120, 'active')",
            [src1_id],
        )
        .expect("insert page A");
        let page_a_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count, status)
             VALUES (?1, 'guide.md', 'Guide', 'Beta uniquebeta', 'h2', 80, 'active')",
            [src1_id],
        )
        .expect("insert page B");
        let page_b_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count, status)
             VALUES (?1, 'old.md', 'Old', 'Gamma', 'h3', 50, 'stale')",
            [src1_id],
        )
        .expect("insert page C");

        conn.execute(
            "INSERT INTO pages (source_id, uri, title, content_md, content_hash, word_count, status)
             VALUES (?1, 'broken.md', 'Broken', 'Delta', 'h4', 30, 'error')",
            [src1_id],
        )
        .expect("insert page D");

        // Sections for source 1
        conn.execute(
            "INSERT INTO sections (page_id, source_id, ordinal, heading, heading_path, level, content_md, word_count)
             VALUES (?1, ?2, 0, 'Overview', 'Intro > Overview', 1, 'Contains sectiontoken.', 2)",
            [page_a_id, src1_id],
        )
        .expect("insert section");

        // Revisions for source 1
        conn.execute(
            "INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff, changed_at)
             VALUES (?1, 'old1', 'h1', '@@ -1 +1 @@\n-old\n+new', '2026-11-20T10:00:00Z')",
            [page_a_id],
        )
        .expect("insert revision A");
        conn.execute(
            "INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff, changed_at)
             VALUES (?1, 'old2', 'h2', '@@ -1 +1 @@\n-foo\n+bar', '2026-11-21T12:00:00Z')",
            [page_b_id],
        )
        .expect("insert revision B");

        // Sync run for source 1
        conn.execute(
            "INSERT INTO sync_runs (source_id, started_at, finished_at, status, pages_added)
             VALUES (?1, '2026-11-21T12:00:00Z', '2026-11-21T12:00:02Z', 'ok', 4)",
            [src1_id],
        )
        .expect("insert sync_run");

        // Verify v_sources counts
        type SourceRow = (i64, String, i64, i64, i64, i64);
        let source_rows: Vec<SourceRow> = conn
            .prepare(
                "SELECT id, name, active_pages, stale_pages, error_pages, total_words
                 FROM v_sources ORDER BY id",
            )
            .expect("prepare v_sources")
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .expect("query v_sources")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect v_sources");

        assert_eq!(
            source_rows,
            vec![
                (src1_id, "rust-docs".to_string(), 2, 1, 1, 280),
                (src2_id, "empty-docs".to_string(), 0, 0, 0, 0),
            ]
        );

        let (max_pages, max_depth, render_js, refresh_interval_secs): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT max_pages, max_depth, render_js, refresh_interval_secs
                 FROM v_sources WHERE id = ?1",
                [src1_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("query extended columns on v_sources");
        assert_eq!(
            (max_pages, max_depth, render_js, refresh_interval_secs),
            (500, 5, 0, 86400)
        );

        // Verify v_recent_changes order and columns
        type ChangeRow = (
            i64,
            i64,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        );
        let changes: Vec<ChangeRow> = conn
            .prepare(
                "SELECT page_id, source_id, source_name, uri, title, previous_hash, new_hash, unified_diff, changed_at
                 FROM v_recent_changes",
            )
            .expect("prepare v_recent_changes")
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            })
            .expect("query v_recent_changes")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect v_recent_changes");

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].0, page_b_id);
        assert_eq!(changes[0].1, src1_id);
        assert_eq!(changes[0].2, "rust-docs");
        assert_eq!(changes[0].3, "guide.md");
        assert_eq!(changes[0].4, "Guide");
        assert_eq!(changes[0].5, "old2");
        assert_eq!(changes[0].6, "h2");
        assert_eq!(changes[0].8, "2026-11-21T12:00:00Z");

        assert_eq!(changes[1].0, page_a_id);
        assert_eq!(changes[1].8, "2026-11-20T10:00:00Z");

        // Deleting source 1 must cascade to pages, sections, page_revisions, sync_runs, AND FTS indexes
        conn.execute("DELETE FROM sources WHERE id = ?1", [src1_id])
            .expect("delete source 1");

        let remaining_pages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages WHERE source_id = ?1",
                [src1_id],
                |r| r.get(0),
            )
            .expect("count pages");
        let remaining_sections: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections WHERE source_id = ?1",
                [src1_id],
                |r| r.get(0),
            )
            .expect("count sections");
        let remaining_revisions: i64 = conn
            .query_row("SELECT COUNT(*) FROM page_revisions", [], |r| r.get(0))
            .expect("count page_revisions");
        let remaining_sync_runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sync_runs WHERE source_id = ?1",
                [src1_id],
                |r| r.get(0),
            )
            .expect("count sync_runs");

        assert_eq!(remaining_pages, 0);
        assert_eq!(remaining_sections, 0);
        assert_eq!(remaining_revisions, 0);
        assert_eq!(remaining_sync_runs, 0);

        let fts_pages_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'uniquealpha'",
                [],
                |r| r.get(0),
            )
            .expect("query pages_fts after cascade");
        let fts_sections_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sections_fts WHERE sections_fts MATCH 'sectiontoken'",
                [],
                |r| r.get(0),
            )
            .expect("query sections_fts after cascade");

        assert_eq!(fts_pages_count, 0);
        assert_eq!(fts_sections_count, 0);

        conn.execute(
            "INSERT INTO pages_fts(pages_fts) VALUES('integrity-check')",
            [],
        )
        .expect("pages_fts integrity-check after cascade should pass");
        conn.execute(
            "INSERT INTO sections_fts(sections_fts) VALUES('integrity-check')",
            [],
        )
        .expect("sections_fts integrity-check after cascade should pass");
    }
}
