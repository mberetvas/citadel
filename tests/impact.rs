//! End-to-end checks of `citadel impact` against a throwaway vault and project directory.

use std::process::{Command, Output};

use citadel::config::VaultConfig;
use tempfile::{tempdir, TempDir};

struct Env {
    tmp: TempDir,
}

impl Env {
    /// A project citing a stale, a changed and an unknown URL.
    fn new() -> Self {
        let tmp = tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join("src")).expect("project");
        std::fs::write(
            project.join("src/a.rs"),
            "// https://ex.com/gone\n// https://ex.com/changed\n// https://ex.com/unknown\n",
        )
        .expect("write");
        let config = VaultConfig::new(tmp.path().join("data"));
        let conn = citadel::db::open_rw_db(&config.db_path()).expect("db");
        conn.execute_batch(
            "INSERT INTO sources (id, name, kind, origin)
                 VALUES (1, 'ex-docs', 'web', 'https://ex.com/');
             INSERT INTO pages (id, source_id, uri, content_md, content_hash, status)
                 VALUES (1, 1, 'https://ex.com/gone', 'b', 'h', 'stale'),
                        (2, 1, 'https://ex.com/changed', 'b', 'h', 'active');
             INSERT INTO page_revisions (page_id, previous_hash, new_hash, unified_diff)
                 VALUES (2, 'p', 'h', '@@ -1 +1 @@
-a
+b');",
        )
        .expect("seed");
        Self { tmp }
    }

    fn impact(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_citadel"))
            .arg("impact")
            .args(args)
            .env("CITADEL_HOME", self.tmp.path().join("data"))
            .env("CITADEL_NO_UPDATE_CHECK", "1")
            .current_dir(self.tmp.path().join("project"))
            .output()
            .expect("run citadel impact")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("utf8")
}

#[test]
fn prints_affected_pages_with_the_places_that_cite_them() {
    let env = Env::new();
    let out = env.impact(&[]);
    assert!(out.status.success(), "{out:?}");
    let text = stdout(&out);
    let gone = text
        .find("gone     ex-docs  https://ex.com/gone\n")
        .expect("gone");
    let changed = text
        .find("changed  ex-docs  https://ex.com/changed  (20")
        .expect("changed");
    assert!(gone < changed, "{text}");
    assert!(
        text.contains(", 1 added, 1 removed)\n           src/a.rs:2\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "Scanned 1 file, 3 distinct URLs. Pages: 1 gone, 0 failing, 1 changed, \
             0 current. URLs not in the vault: 1.\n"
        ),
        "{text}"
    );
    // A relative PATH argument stays in front of the printed paths.
    assert!(stdout(&env.impact(&["src"])).contains("src/a.rs:1\n"));
}

#[test]
fn prints_json_with_the_affected_pages_and_counts() {
    let env = Env::new();
    let out = env.impact(&["--json"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["pages"][0]["verdict"], "gone");
    assert_eq!(json["pages"][0]["source"], "ex-docs");
    assert_eq!(json["pages"][0]["uri"], "https://ex.com/gone");
    for key in ["changed_at", "lines_added", "lines_removed"] {
        assert!(json["pages"][0][key].is_null(), "{key}: {json}");
    }
    assert_eq!(json["pages"][0]["diff_truncated"], false);
    assert_eq!(
        json["pages"][0]["cited_at"],
        serde_json::json!([{"file": "src/a.rs", "line": 1}])
    );
    assert_eq!(json["pages"][1]["lines_added"], 1);
    assert_eq!(
        json["summary"],
        serde_json::json!({
            "files_scanned": 1, "urls": 3, "gone": 1, "failing": 0, "changed": 1,
            "current": 0, "not_in_vault": 1
        })
    );
    assert_eq!(json["warnings"], serde_json::json!([]));
}

#[test]
fn check_exits_1_with_the_report_only_when_a_page_is_affected() {
    let env = Env::new();
    for args in [&["--check"][..], &["--check", "--json"]] {
        let out = env.impact(args);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(stdout(&out).contains("https://ex.com/gone"), "{out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
    }
    let out = env.impact(&["--check", "--exclude", "src"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn check_passes_when_every_cited_page_is_current_or_unknown() {
    let env = Env::new();
    std::fs::write(
        env.tmp.path().join("project/src/a.rs"),
        "https://ex.com/unknown",
    )
    .expect("write");
    assert_eq!(env.impact(&["--check"]).status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn a_tree_deeper_than_the_open_file_limit_is_scanned_whole() {
    let env = Env::new();
    let mut deep = env.tmp.path().join("project/deep");
    for _ in 0..100 {
        deep.push("d");
    }
    std::fs::create_dir_all(&deep).expect("dirs");
    std::fs::write(deep.join("a.md"), "https://ex.com/gone").expect("write");
    let out = Command::new("sh")
        .arg("-c")
        .arg("ulimit -n 64 && exec \"$0\" impact deep")
        .arg(env!("CARGO_BIN_EXE_citadel"))
        .env("CITADEL_HOME", env.tmp.path().join("data"))
        .env("CITADEL_NO_UPDATE_CHECK", "1")
        .current_dir(env.tmp.path().join("project"))
        .output()
        .expect("run");
    let text = stdout(&out);
    assert!(text.contains("d/d/a.md:1"), "{text}");
    assert!(!text.contains("Warning"), "{text}");
}

#[test]
fn check_exits_1_when_a_page_only_changed() {
    let env = Env::new();
    std::fs::write(
        env.tmp.path().join("project/src/a.rs"),
        "https://ex.com/changed",
    )
    .expect("write");
    assert_eq!(env.impact(&["--check"]).status.code(), Some(1));
}

#[test]
fn since_narrows_the_window_and_is_validated() {
    let env = Env::new();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let text = stdout(&env.impact(&["--since", "1s"]));
    assert!(text.contains("0 changed, 1 current"), "{text}");
    for bad in ["0", "soon"] {
        let out = env.impact(&["--since", bad]);
        assert_eq!(out.status.code(), Some(1), "{bad}: {out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
    }
}
