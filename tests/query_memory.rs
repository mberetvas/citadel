//! Memory limits of read-only queries. Each query runs in its own `citadel` process: the
//! SQLite heap limit covers a whole process, so a greedy query here must not starve other tests.
use std::process::{Command, Output};

use tempfile::{TempDir, tempdir};

fn vault_with_page(content: &str) -> TempDir {
    let vault = tempdir().expect("vault tempdir");
    let conn = citadel::db::open_rw_db(&vault.path().join("vault.db")).expect("open vault");
    conn.execute_batch(
        "INSERT INTO sources (id, name, kind, origin) VALUES (1, 'notes', 'local', '/tmp/notes')",
    )
    .expect("insert source");
    conn.execute(
        "INSERT INTO pages (source_id, uri, title, content_md, content_hash)
         VALUES (1, 'a.md', 'A', ?1, 'h')",
        [content],
    )
    .expect("insert page");
    vault
}

fn query(vault: &TempDir, sql: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_citadel"))
        .args(["query", "--format", "json", sql])
        .env("CITADEL_HOME", vault.path())
        .env("CITADEL_NO_UPDATE_CHECK", "1")
        .output()
        .expect("run citadel query")
}

/// Each query needs over 512 MB, by a different route: one value, many live values, and
/// functions that grow a buffer before SQLite checks its length.
#[test]
fn a_query_that_needs_too_much_memory_is_refused() {
    let vault = vault_with_page(&"word ".repeat(1500));
    let wide = vec!["zeroblob(30000000) || ''"; 40].join(", ");
    for sql in [
        "SELECT length(randomblob(600000000))".to_string(),
        format!("SELECT {wide}"),
        "SELECT length(highlight(pages_fts, 1, hex(zeroblob(500000)), '')) \
         FROM pages_fts WHERE pages_fts MATCH 'word'"
            .to_string(),
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40) \
         SELECT length(json_group_array(hex(zeroblob(15000000 + i)))) FROM n"
            .to_string(),
    ] {
        let out = query(&vault, &sql);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let sql: String = sql.chars().take(80).collect();
        assert!(!out.status.success(), "{sql} succeeded");
        assert!(stderr.contains("512 MiB"), "{sql}: {stderr}");
    }
}

/// A local Source without a page ceiling can store a page this large.
#[test]
fn a_page_of_40_mib_stays_readable() {
    let vault = vault_with_page(&"word ".repeat(8 * 1024 * 1024));
    for sql in [
        "SELECT length(content_md), substr(content_md, 1, 20), content_md FROM pages",
        "SELECT * FROM pages",
    ] {
        let out = query(&vault, sql);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{sql}: {stderr}");
    }
}
