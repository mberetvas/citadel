//! `citadel pack` through the CLI.

use super::testing::{self, Vault};
use crate::ingest::sha256_hex;

fn two_sources() -> Vault {
    let vault = Vault::new();
    vault.source(
        "docs",
        &[(
            "guide.md",
            "# Guide\n\nmerge now\n\n## Extra\n\nmerge later on\n",
        )],
    );
    vault.source("notes", &[("n.md", "# Note\n\nmerge notes here too\n")]);
    vault
}

fn path(vault: &Vault, name: &str) -> String {
    vault.dir.path().join(name).to_string_lossy().into_owned()
}

fn ok(vault: &Vault, args: &[&str]) -> String {
    let (out, result) = vault.run(args);
    result.unwrap_or_else(|e| panic!("{args:?}: {e:?} {out}"));
    out
}

fn fails(vault: &Vault, args: &[&str]) -> String {
    let (out, result) = vault.run(args);
    let err = result.expect_err("must fail");
    assert!(out.is_empty(), "nothing on stdout: {out}");
    err.to_string()
}

fn db_hash(vault: &Vault) -> String {
    sha256_hex(std::fs::read(vault.config().db_path()).expect("db"))
}

#[test]
fn build_to_stdout_prints_exactly_the_file_it_would_write() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    let before = db_hash(&vault);
    let printed = ok(&vault, &["pack", "build", "merge"]);
    assert!(printed.starts_with("<!-- citadel-pack v1\n"), "{printed}");
    let summary = ok(&vault, &["pack", "build", "merge", "--output", &file]);
    assert_eq!(std::fs::read_to_string(&file).expect("pack"), printed);
    assert_eq!(
        summary,
        format!("Wrote {file}: 3 Sections, 9 words from docs, notes.\n")
    );
    assert_eq!(db_hash(&vault), before, "the vault is only read");
}

#[test]
fn build_takes_the_source_filter_and_budget() {
    let vault = two_sources();
    let printed = ok(
        &vault,
        &[
            "pack", "build", "merge", "--source", "notes", "--source", "docs", "--source", "docs",
        ],
    );
    let manifest = printed.lines().nth(1).expect("manifest");
    assert!(
        manifest.contains(r#""sources":["docs","notes"]"#),
        "{manifest}"
    );
    assert!(manifest.contains(r#""max_words":3000"#), "{manifest}");
    let small = ok(&vault, &["pack", "build", "merge", "--max-words", "2"]);
    assert!(
        small.contains("merge now") && !small.contains("merge later"),
        "{small}"
    );
    fails(&vault, &["pack", "build", "merge", "--max-words", "0"]);
    fails(&vault, &["pack", "build", "merge", "--force"]);
}

#[test]
fn build_refuses_to_replace_a_file_without_force_and_never_writes_through_a_symlink() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    std::fs::write(&file, "mine").expect("seed");
    let err = fails(&vault, &["pack", "build", "merge", "--output", &file]);
    assert!(err.contains("--force"), "{err}");
    let err = fails(
        &vault,
        &["pack", "build", "absent", "--output", &file, "--force"],
    );
    assert!(err.contains("no Section"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).expect("kept"), "mine");
    ok(
        &vault,
        &["pack", "build", "merge", "--output", &file, "--force"],
    );

    #[cfg(unix)]
    for target in [file.clone(), path(&vault, "nowhere")] {
        let link = path(&vault, "link.md");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let before = std::fs::read_to_string(&file).expect("pack");
        let err = fails(
            &vault,
            &["pack", "build", "merge", "--output", &link, "--force"],
        );
        assert!(err.contains("symlink"), "{err}");
        let err = fails(&vault, &["pack", "refresh", &link]);
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).expect("pack"), before);
        assert!(!std::path::Path::new(&path(&vault, "nowhere")).exists());
    }
}

#[test]
fn check_after_a_sync_names_only_the_changed_section_and_refresh_clears_it() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let clean = ok(&vault, &["pack", "check", &file]);
    assert_eq!(
        clean,
        format!("{file}: 3 current, 0 changed, 0 stale, 0 missing.\n")
    );

    vault.write(
        "docs",
        "guide.md",
        "# Guide\n\nmerge now\n\n## Extra\n\nmerge sooner\n",
    );
    ok(&vault, &["sync", "docs"]);
    let before = db_hash(&vault);
    let (report, result) = vault.run(&["pack", "check", &file]);
    assert!(result.expect_err("exit 1").is::<crate::cli::SilentExit>());
    assert_eq!(
        report,
        format!(
            "changed  docs | Guide > Extra | guide.md\n\
             {file}: 2 current, 1 changed, 0 stale, 0 missing.\n"
        )
    );
    let (json, result) = vault.run(&["pack", "check", &file, "--json"]);
    assert!(result.is_err());
    assert!(json.starts_with("{\n  \"file\": "), "indented: {json}");
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(json["file"], file.as_str());
    assert_eq!(json["edited"], false);
    assert_eq!(
        json["summary"],
        serde_json::json!({"current": 2, "changed": 1, "stale": 0, "missing": 0})
    );
    assert_eq!(json["sections"].as_array().expect("sections").len(), 3);
    assert!(json["sections"].as_array().expect("sections").contains(&serde_json::json!(
        {"source": "docs", "uri": "guide.md", "heading_path": "Guide > Extra", "verdict": "changed"}
    )));

    let refreshed = ok(&vault, &["pack", "refresh", &file]);
    assert!(refreshed.starts_with("Refreshed "), "{refreshed}");
    ok(&vault, &["pack", "check", &file]);
    assert_eq!(db_hash(&vault), before);
}

#[test]
fn check_tells_moved_stale_missing_and_edited_apart() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);

    // A Section inserted above moves the others: still current.
    vault.write(
        "docs",
        "guide.md",
        "# New\n\nfresh\n\n# Guide\n\nmerge now\n\n## Extra\n\nmerge later on\n",
    );
    ok(&vault, &["sync", "docs"]);
    ok(&vault, &["pack", "check", &file]);

    // A Stale page is stale whatever its text.
    vault.sql("UPDATE pages SET status = 'error' WHERE uri = 'n.md'");
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(
        report.contains("stale    notes | Note | n.md\n"),
        "{report}"
    );
    vault.sql("UPDATE pages SET status = 'stale' WHERE uri = 'n.md'");
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(
        report.contains("2 current, 0 changed, 1 stale, 0 missing."),
        "{report}"
    );

    ok(&vault, &["rm", "notes", "--yes"]);
    let (report, result) = vault.run(&["pack", "check", &file]);
    assert!(result.is_err());
    assert!(
        report.contains("missing  notes | Note | n.md\n"),
        "{report}"
    );

    ok(
        &vault,
        &["pack", "build", "merge", "--output", &file, "--force"],
    );
    let text = std::fs::read_to_string(&file).expect("pack");
    std::fs::write(&file, format!("{text}note to self\n")).expect("edit");
    let (report, result) = vault.run(&["pack", "check", &file]);
    assert!(result.is_err(), "edited exits 1 with every Section current");
    assert!(report.contains("edited   "), "{report}");
    assert!(report.contains("2 current, 0 changed"), "{report}");
}

#[test]
fn check_on_a_missing_vault_reports_every_section_missing_and_creates_nothing() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let empty = Vault::new();
    let (report, result) = empty.run(&["pack", "check", &file]);
    assert!(result.is_err());
    assert!(
        report.contains("0 current, 0 changed, 0 stale, 3 missing."),
        "{report}"
    );
    let err = fails(&empty, &["pack", "refresh", &file]);
    assert!(err.contains("no vault"), "{err}");
    let err = fails(&empty, &["pack", "build", "merge"]);
    assert!(err.contains("no vault"), "{err}");
    assert!(!empty.config().db_path().exists());
}

#[test]
fn refresh_keeps_edits_and_failed_rebuilds_from_being_lost() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(
        &vault,
        &[
            "pack", "build", "merge", "--source", "notes", "--output", &file,
        ],
    );
    let built = std::fs::read_to_string(&file).expect("pack");
    let modified = |f: &str| {
        std::fs::metadata(f)
            .and_then(|m| m.modified())
            .expect("mtime")
    };
    let written = modified(&file);
    let out = ok(&vault, &["pack", "refresh", &file]);
    assert_eq!(out, format!("{file} is already up to date.\n"));
    assert_eq!(modified(&file), written, "not rewritten");

    let edited = format!("{built}note to self\n");
    std::fs::write(&file, &edited).expect("edit");
    let err = fails(&vault, &["pack", "refresh", &file]);
    assert!(err.contains("--force"), "{err}");
    assert_eq!(std::fs::read_to_string(&file).expect("kept"), edited);
    ok(&vault, &["pack", "refresh", &file, "--force"]);
    assert_eq!(std::fs::read_to_string(&file).expect("rebuilt"), built);

    ok(&vault, &["rm", "notes", "--yes"]);
    let err = fails(&vault, &["pack", "refresh", &file]);
    assert!(err.contains("source 'notes' not found"), "{err}");
    assert!(err.contains(&format!("cannot refresh {file}")), "{err}");
    assert_eq!(std::fs::read_to_string(&file).expect("kept"), built);
}

#[test]
fn a_bad_or_hostile_file_is_a_clear_error_and_prints_no_raw_control_characters() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    for (text, expected) in [
        ("# Notes\n".as_bytes(), "not a citadel pack"),
        (b"\xff\xfe", "not a citadel pack"),
        (
            b"<!-- citadel-pack v9\n{}\n-->\n",
            "unsupported pack version",
        ),
        (b"<!-- citadel-pack v1\n{\n-->\n", "invalid pack manifest"),
        (
            b"<!-- citadel-pack v\x1b\n{}\n-->\n",
            "unsupported pack version 'v\\x1b'",
        ),
    ] {
        std::fs::write(&file, text).expect("write");
        for command in ["check", "refresh"] {
            let err = fails(&vault, &["pack", command, &file]);
            assert!(err.contains(expected), "{err}");
            assert!(err.contains(&file), "{err}");
            assert!(!err.contains('\u{1b}'), "{err:?}");
        }
    }
    let err = fails(&vault, &["pack", "check", &path(&vault, "vault")]);
    assert!(err.contains("not a regular file"), "{err}");
    std::fs::write(&file, vec![b'a'; 16 * 1024 * 1024 + 1]).expect("big");
    let err = fails(&vault, &["pack", "check", &file]);
    assert!(err.contains("larger than 16 MiB"), "{err}");

    let hostile = concat!(
        "<!-- citadel-pack v1\n",
        r#"{"terms":"merge","sources":["x\u001b' OR 1=1"],"max_words":5,"pack_sha256":"","#,
        r#""sections":[{"source":"s\u001b","uri":"u\u202e","heading_path":"h\nx","#,
        r#""ordinal":0,"last_changed_at":"","sha256":""}]}"#,
        "\n-->\n"
    );
    std::fs::write(&file, hostile).expect("write");
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(
        report.contains("missing  s\\x1b | h\\x0ax | u\\u{202E}\n"),
        "{report}"
    );
    let err = fails(&vault, &["pack", "refresh", &file, "--force"]);
    assert!(err.contains("source 'x\\x1b' OR 1=1' not found"), "{err}");
}

#[test]
fn refresh_keeps_the_budget_the_manifest_records() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(
        &vault,
        &[
            "pack",
            "build",
            "merge",
            "--max-words",
            "2",
            "--output",
            &file,
        ],
    );
    let out = ok(&vault, &["pack", "refresh", &file]);
    assert_eq!(out, format!("{file} is already up to date.\n"));
}

#[test]
fn check_looks_up_a_page_in_its_own_source() {
    let vault = Vault::new();
    vault.source("first", &[("same.md", "# A\n\nshared other text\n")]);
    vault.source("second", &[("same.md", "# A\n\nshared packed text\n")]);
    let file = path(&vault, "pack.md");
    ok(
        &vault,
        &[
            "pack", "build", "shared", "--source", "second", "--output", &file,
        ],
    );
    ok(&vault, &["pack", "check", &file]);

    ok(&vault, &["rm", "second", "--yes"]);
    let (report, result) = vault.run(&["pack", "check", &file]);
    assert!(result.is_err());
    assert!(
        report.contains("missing  second | A | same.md\n"),
        "{report}"
    );
}

/// A replaced file is a new one: a hard link to the old file keeps the old text.
#[test]
fn build_and_refresh_replace_the_file_instead_of_writing_into_it() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    std::fs::write(&file, "mine").expect("seed");
    let kept = path(&vault, "kept-build.md");
    std::fs::hard_link(&file, &kept).expect("link");
    ok(
        &vault,
        &["pack", "build", "merge", "--output", &file, "--force"],
    );
    assert_eq!(std::fs::read_to_string(&kept).expect("old"), "mine");

    let built = std::fs::read_to_string(&file).expect("pack");
    let kept = path(&vault, "kept-refresh.md");
    std::fs::hard_link(&file, &kept).expect("link");
    vault.write("notes", "n.md", "# Note\n\nmerge rewritten\n");
    ok(&vault, &["sync", "notes"]);
    ok(&vault, &["pack", "refresh", &file]);
    assert_eq!(std::fs::read_to_string(&kept).expect("old"), built);
}

#[test]
fn a_write_that_cannot_happen_names_the_path() {
    let vault = two_sources();
    let folder = path(&vault, "docs");
    for extra in [&["--force"][..], &[]] {
        let mut args = vec!["pack", "build", "merge", "--output", folder.as_str()];
        args.extend_from_slice(extra);
        let err = fails(&vault, &args);
        assert!(
            err.contains(&format!("{folder} is not a regular file")),
            "{err}"
        );
    }
    let orphan = path(&vault, "no-such-folder/pack.md");
    let err = fails(&vault, &["pack", "build", "merge", "--output", &orphan]);
    assert!(err.contains(&format!("cannot write {orphan}")), "{err}");
}

#[test]
fn a_summary_of_one_is_singular() {
    let vault = Vault::new();
    vault.source("docs", &[("a.md", "# A\n\nsolo\n")]);
    let file = path(&vault, "pack.md");
    let summary = ok(&vault, &["pack", "build", "solo", "--output", &file]);
    assert_eq!(
        summary,
        format!("Wrote {file}: 1 Section, 1 word from docs.\n")
    );
}

#[test]
fn a_pack_is_never_written_inside_the_data_directory() {
    let vault = two_sources();
    let data = vault.config().data_dir;
    let db = data.join("vault.db");
    let before = db_hash(&vault);
    let mut targets = vec![
        db.clone(),
        data.join("new.md"),
        vault.dir.path().join("docs/../vault/vault.db"),
    ];
    #[cfg(unix)]
    {
        let link = vault.dir.path().join("linked");
        std::os::unix::fs::symlink(&data, &link).expect("symlink");
        targets.push(link.join("vault.db"));
    }
    // Only a case-insensitive filesystem has this second name.
    let upper = vault.dir.path().join("VAULT");
    if upper.exists() {
        targets.push(upper.join("vault.db"));
    }
    for target in targets {
        let target = target.to_string_lossy().into_owned();
        let err = fails(
            &vault,
            &["pack", "build", "merge", "--output", &target, "--force"],
        );
        assert!(err.contains("inside the Citadel data directory"), "{err}");
    }
    assert!(!data.join("new.md").exists());

    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let inside = data.join("copy.md");
    std::fs::copy(&file, &inside).expect("copy");
    let err = fails(&vault, &["pack", "refresh", &inside.to_string_lossy()]);
    assert!(err.contains("inside the Citadel data directory"), "{err}");
    assert_eq!(db_hash(&vault), before);
}

/// Each path names, or looks like it names, a file that must survive. None passes --force.
#[cfg(unix)]
#[test]
fn an_odd_output_path_never_reaches_the_file_behind_it() {
    use std::os::unix::fs::symlink;

    let vault = two_sources();
    let pack = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &pack]);
    let hand = path(&vault, "hand.md");
    std::fs::write(&hand, "written by hand\n").expect("seed");
    let db = vault.config().db_path();
    symlink(&hand, path(&vault, "link.md")).expect("symlink");
    symlink(&db, path(&vault, "db.md")).expect("symlink");
    symlink(path(&vault, "gone"), path(&vault, "dangling.md")).expect("symlink");
    let before = db_hash(&vault);
    let built = std::fs::read(&pack).expect("pack");

    for name in [
        "hand.md",
        "link.md",
        "db.md",
        "dangling.md",
        "pack.md",
        "new.md",
    ] {
        for tail in ["/", "/.", "//"] {
            let target = path(&vault, name) + tail;
            let err = fails(&vault, &["pack", "build", "merge", "--output", &target]);
            assert!(err.contains("does not name a file"), "{target}: {err}");
            let err = fails(&vault, &["pack", "refresh", &target]);
            assert!(err.contains("does not name a file"), "{target}: {err}");
        }
    }
    for target in [path(&vault, "docs/.."), String::from(".")] {
        let err = fails(&vault, &["pack", "build", "merge", "--output", &target]);
        assert!(err.contains("does not name a file"), "{target}: {err}");
    }
    for name in ["link.md", "db.md", "dangling.md"] {
        let target = path(&vault, name);
        let err = fails(&vault, &["pack", "build", "merge", "--output", &target]);
        assert!(err.contains("symlink"), "{err}");
    }
    // Anything but "nothing there" refuses: a file cannot be a folder.
    let under_file = hand.clone() + "/x.md";
    // Refused before the search, which would otherwise report that nothing matches.
    let err = fails(
        &vault,
        &["pack", "build", "absent", "--output", &under_file],
    );
    assert!(err.contains("cannot write"), "{err}");

    assert_eq!(
        std::fs::read_to_string(&hand).expect("hand"),
        "written by hand\n"
    );
    assert_eq!(std::fs::read(&pack).expect("pack"), built);
    assert_eq!(db_hash(&vault), before);
    assert!(!vault.dir.path().join("gone").exists());
    assert!(!vault.dir.path().join("new.md").exists());
}

#[test]
fn a_hard_link_to_the_database_is_never_overwritten() {
    let vault = two_sources();
    let linked = vault.dir.path().join("hard.db");
    std::fs::hard_link(vault.config().db_path(), &linked).expect("link");
    let before = db_hash(&vault);
    let target = linked.to_string_lossy().into_owned();
    let err = fails(
        &vault,
        &["pack", "build", "merge", "--output", &target, "--force"],
    );
    assert!(err.contains("is the vault database"), "{err}");
    assert_eq!(db_hash(&vault), before);
}

#[cfg(unix)]
#[test]
fn the_database_is_never_overwritten_wherever_it_lives() {
    let vault = two_sources();
    let db = vault.config().db_path();
    let elsewhere = vault.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("mkdir");
    let real = elsewhere.join("data.sqlite");
    std::fs::rename(&db, &real).expect("move");
    std::os::unix::fs::symlink(&real, &db).expect("symlink");
    let linked = vault.dir.path().join("hard.db");
    std::fs::hard_link(&real, &linked).expect("link");
    let before = db_hash(&vault);

    // Anything SQLite may name after the database, in any letter case.
    let beside = ["", "-wal", "-shm", "-journal", "-mj0123"]
        .map(|suffix| elsewhere.join(format!("data.sqlite{suffix}")));
    let cased = ["DATA.SQLITE-WAL", "Data.Sqlite-Journal"].map(|name| elsewhere.join(name));
    for target in beside.into_iter().chain(cased).chain([linked]) {
        let target = target.to_string_lossy().into_owned();
        let err = fails(
            &vault,
            &["pack", "build", "merge", "--output", &target, "--force"],
        );
        assert!(err.contains("is the vault database"), "{target}: {err}");
    }
    // A hard link to a file SQLite keeps is that file under another name.
    for suffix in ["-wal", "-shm"] {
        let kept = elsewhere.join(format!("data.sqlite{suffix}"));
        std::fs::write(&kept, "").expect("seed");
        let link = vault.dir.path().join(format!("hard{suffix}"));
        std::fs::hard_link(&kept, &link).expect("link");
        let target = link.to_string_lossy().into_owned();
        let err = fails(
            &vault,
            &["pack", "build", "merge", "--output", &target, "--force"],
        );
        assert!(err.contains("is the vault database"), "{target}: {err}");
        std::fs::remove_file(&kept).expect("clean up");
    }
    assert_eq!(db_hash(&vault), before);
    // Other names beside it, and the same name elsewhere, are ordinary files.
    for ordinary in [
        elsewhere.join("notes.md"),
        vault.dir.path().join("data.sqlite"),
    ] {
        let ordinary = ordinary.to_string_lossy().into_owned();
        ok(&vault, &["pack", "build", "merge", "--output", &ordinary]);
    }
}

#[test]
fn a_pack_kept_in_a_source_folder_never_packs_itself() {
    for level in ["none", "low", "high"] {
        let vault = Vault::new();
        vault.write("docs", "a.md", "# Models\n\nincremental rows\n");
        let folder = path(&vault, "docs");
        ok(
            &vault,
            &["add", &folder, "--name", "docs", "--safety-level", level],
        );
        let file = path(&vault, "docs/pack.md");
        ok(&vault, &["pack", "build", "incremental", "--output", &file]);
        let built = std::fs::read_to_string(&file).expect("pack");
        for round in 0..2 {
            ok(&vault, &["sync", "docs"]);
            let out = ok(&vault, &["pack", "refresh", &file]);
            assert_eq!(
                out,
                format!("{file} is already up to date.\n"),
                "{level} round {round}"
            );
        }
        assert_eq!(std::fs::read_to_string(&file).expect("pack"), built);
        ok(&vault, &["pack", "check", &file]);
    }
}

#[cfg(unix)]
#[test]
fn a_fifo_and_a_read_only_folder_are_errors() {
    use std::os::unix::fs::PermissionsExt as _;

    let vault = two_sources();
    let fifo = path(&vault, "fifo");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    for args in [
        &["pack", "check", fifo.as_str()][..],
        &["pack", "refresh", &fifo],
        &["pack", "build", "merge", "--output", &fifo, "--force"],
    ] {
        let err = fails(&vault, args);
        assert!(err.contains("not a regular file"), "{err}");
    }

    let locked = vault.dir.path().join("locked");
    std::fs::create_dir(&locked).expect("mkdir");
    let mode = |m| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(m));
    mode(0o500).expect("chmod");
    let file = path(&vault, "locked/pack.md");
    let err = fails(&vault, &["pack", "build", "merge", "--output", &file]);
    mode(0o700).expect("chmod");
    assert!(err.contains(&format!("cannot write {file}")), "{err}");
}

#[test]
fn json_report_holds_no_raw_control_or_covert_characters() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    let manifest = concat!(
        "<!-- citadel-pack v1\n",
        r#"{"terms":"a","sources":[],"max_words":5,"pack_sha256":"","sections":["#,
        r#"{"source":"s\u001b","uri":"u\u202e\u009b\u007f","heading_path":"h\nx\udb40\udc41","#,
        r#""ordinal":0,"last_changed_at":"","sha256":""}]}"#,
        "\n-->\n"
    );
    std::fs::write(&file, manifest).expect("write");
    let (json, _) = vault.run(&["pack", "check", &file, "--json"]);
    for raw in ['\u{1b}', '\u{202e}', '\u{9b}', '\u{7f}', '\u{e0041}'] {
        assert!(!json.contains(raw), "{raw:?} in {json}");
    }
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(json["sections"][0]["uri"], "u\u{202e}\u{9b}\u{7f}");
    assert_eq!(json["sections"][0]["heading_path"], "h\nx\u{e0041}");
}

#[cfg(unix)]
#[test]
fn paths_and_source_names_are_escaped_in_messages() {
    let vault = two_sources();
    vault.sql("UPDATE sources SET name = 'do' || char(27) || 'cs' WHERE name = 'docs'");
    let file = path(&vault, "p\u{1b}.md");
    let summary = ok(&vault, &["pack", "build", "merge", "--output", &file]);
    assert!(
        summary.contains("p\\x1b.md") && summary.contains("do\\x1bcs"),
        "{summary}"
    );
    for args in [
        &["pack", "check", file.as_str()][..],
        &["pack", "refresh", &file],
    ] {
        let out = ok(&vault, args);
        assert!(
            out.contains("p\\x1b.md") && !out.contains('\u{1b}'),
            "{out}"
        );
    }
    // In JSON the path is a value, which reads back as it was given.
    let json = ok(&vault, &["pack", "check", &file, "--json"]);
    let json: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(json["file"], file.as_str());
}

#[test]
fn a_pack_too_large_to_check_is_not_built() {
    let vault = Vault::new();
    vault.source("docs", &[("a.md", "# Heading\n\nsmall\n")]);
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "heading", "--output", &file]);
    let built = std::fs::read(&file).expect("pack");
    vault.sql("UPDATE sections SET content_md = printf('%.*c', 17000000, 'a')");
    // To standard output, to a file and on refresh alike.
    let elsewhere = path(&vault, "other.md");
    for args in [
        &["pack", "build", "heading"][..],
        &["pack", "build", "heading", "--output", &elsewhere],
        &["pack", "refresh", &file],
    ] {
        let err = fails(&vault, args);
        assert!(err.contains("exceed 16 MiB"), "{err}");
    }
    assert_eq!(std::fs::read(&file).expect("kept"), built);
    assert!(!std::path::Path::new(&elsewhere).exists());
}

#[test]
fn manifest_records_when_the_page_last_changed() {
    let vault = two_sources();
    vault.sql("UPDATE pages SET last_changed_at = '2001-02-03T04:05:06Z'");
    let printed = ok(&vault, &["pack", "build", "merge"]);
    assert!(
        printed.contains(r#""last_changed_at":"2001\u002d02\u002d03T04:05:06Z""#),
        "{printed}"
    );
}

#[test]
fn a_vault_that_cannot_be_read_names_the_pack() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    vault.sql("PRAGMA user_version = 99");
    for (command, verb) in [("check", "check"), ("refresh", "refresh")] {
        let err = fails(&vault, &["pack", command, &file]);
        assert!(err.contains(&format!("cannot {verb} {file}")), "{err}");
        assert!(err.contains("newer than"), "{err}");
    }
}

/// One category label at most, the right one, and the file's name.
#[test]
fn a_wrapped_error_carries_one_label() {
    let vault = two_sources();
    let timeout = crate::error::VaultError::QueryTimeout("too slow".into());
    assert_eq!(
        super::cannot("check", std::path::Path::new("many.md"), &timeout).to_string(),
        "cannot check many.md: query timed out: too slow"
    );
    // Text from below is escaped like any other.
    let raw = crate::error::VaultError::Other("\u{1b}".into());
    assert_eq!(
        super::cannot("check", std::path::Path::new("p.md"), &raw).to_string(),
        "cannot check p.md: \\x1b"
    );
    // I/O, while writing and while reading.
    let orphan = path(&vault, "no-such-folder/pack.md");
    let err = fails(&vault, &["pack", "build", "merge", "--output", &orphan]);
    assert!(
        err.starts_with(&format!("cannot write {orphan}: I/O error: ")),
        "{err}"
    );
    let absent = path(&vault, "absent.md");
    let err = fails(&vault, &["pack", "check", &absent]);
    assert!(
        err.starts_with(&format!("cannot read {absent}: I/O error: ")),
        "{err}"
    );
    // A rejected pack, and a rejected manifest value found while rebuilding it.
    let file = path(&vault, "pack.md");
    std::fs::write(&file, "# Notes\n").expect("write");
    let err = fails(&vault, &["pack", "check", &file]);
    assert_eq!(
        err,
        format!("cannot read {file}: validation error: not a citadel pack")
    );
    ok(
        &vault,
        &["pack", "build", "merge", "--output", &file, "--force"],
    );
    let text = std::fs::read_to_string(&file).expect("pack");
    std::fs::write(&file, text.replacen("\"merge\"", "\"\"", 1)).expect("edit");
    let err = fails(&vault, &["pack", "refresh", &file, "--force"]);
    assert_eq!(
        err,
        format!("cannot refresh {file}: validation error: the search terms are empty")
    );
}

#[test]
fn a_pack_of_exactly_16_mib_is_built_and_read() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let vault = Vault::new();
    vault.source("docs", &[("a.md", "# Heading\n\nsmall\n")]);
    let around = ok(&vault, &["pack", "build", "heading"]).len() - "small".len();
    let resize = |bytes: usize| {
        vault.sql(&format!(
            "UPDATE sections SET content_md = printf('%.*c', {bytes}, 'a')"
        ))
    };
    let file = path(&vault, "pack.md");
    resize(LIMIT - around);
    ok(&vault, &["pack", "build", "heading", "--output", &file]);
    assert_eq!(std::fs::metadata(&file).expect("pack").len(), LIMIT as u64);
    ok(&vault, &["pack", "check", &file]);
    resize(LIMIT - around + 1);
    let err = fails(&vault, &["pack", "build", "heading"]);
    assert!(err.contains("exceed 16 MiB"), "{err}");
}

/// A bare file name is in the current folder. Neither command gets as far as writing.
#[test]
fn a_bare_file_name_is_resolved_in_the_current_folder() {
    let vault = two_sources();
    let name = "citadel-test-no-such-pack.md";
    let err = fails(&vault, &["pack", "refresh", name]);
    assert!(err.starts_with(&format!("cannot read {name}: ")), "{err}");
    let err = fails(&vault, &["pack", "build", "absent", "--output", name]);
    assert!(err.contains("no Section"), "{err}");
}

#[test]
fn a_folder_below_the_data_directory_is_inside_it() {
    let vault = two_sources();
    let below = vault.config().data_dir.join("sub");
    std::fs::create_dir(&below).expect("mkdir");
    let target = below.join("pack.md").to_string_lossy().into_owned();
    let err = fails(&vault, &["pack", "build", "merge", "--output", &target]);
    assert!(err.contains("inside the Citadel data directory"), "{err}");
}

/// The same URI in two Sources is two Pages.
#[test]
fn check_keeps_pages_of_two_sources_apart() {
    let vault = Vault::new();
    vault.source("first", &[("same.md", "# A\n\nshared first text\n")]);
    vault.source("second", &[("same.md", "# A\n\nshared second text\n")]);
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "shared", "--output", &file]);
    let report = ok(&vault, &["pack", "check", &file]);
    assert!(report.contains("2 current"), "{report}");
}

/// A pack with bytes that are not UTF-8 is not read as if it were merely edited.
#[test]
fn a_pack_that_is_not_utf_8_is_refused() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let mut bytes = std::fs::read(&file).expect("pack");
    bytes.push(0xff);
    std::fs::write(&file, bytes).expect("write");
    for command in ["check", "refresh"] {
        let err = fails(&vault, &["pack", command, &file]);
        assert!(err.contains("not UTF-8"), "{err}");
    }
}

/// Run `args`, changing the files with `change` once the pack is assembled.
fn meanwhile(vault: &Vault, args: &[&str], change: impl FnOnce() + 'static) -> anyhow::Result<()> {
    testing::at("write", change);
    let (_, result) = vault.run(args);
    assert!(testing::ran(), "{args:?} never came to write");
    result
}

fn changed(result: anyhow::Result<()>) {
    let err = result.expect_err("refused").to_string();
    assert!(
        err.contains("changed while the pack was being built; run it again"),
        "{err}"
    );
}

fn read(file: &str) -> String {
    std::fs::read_to_string(file).expect("read")
}

/// No temp file is left beside a pack, written or refused.
fn no_temp_files(vault: &Vault) {
    let left: Vec<_> = std::fs::read_dir(vault.dir.path())
        .expect("dir")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_file_created_during_a_build_is_not_overwritten() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    let theirs = file.clone();
    changed(meanwhile(
        &vault,
        &["pack", "build", "merge", "--output", &file],
        move || std::fs::write(theirs, "theirs").expect("write"),
    ));
    assert_eq!(read(&file), "theirs");
    no_temp_files(&vault);
}

#[cfg(unix)]
#[test]
fn a_symlink_created_during_a_build_is_never_written_through() {
    let vault = two_sources();
    let other = path(&vault, "other.md");
    std::fs::write(&other, "other").expect("seed");
    let db = vault.config().db_path().to_string_lossy().into_owned();
    let before = db_hash(&vault);
    let file = path(&vault, "pack.md");
    for victim in [other.clone(), db] {
        for force in [&["--force"][..], &[]] {
            let _ = std::fs::remove_file(&file);
            let (link, to) = (file.clone(), victim.clone());
            let mut args = vec!["pack", "build", "merge", "--output", file.as_str()];
            args.extend_from_slice(force);
            let result = meanwhile(&vault, &args, move || {
                std::os::unix::fs::symlink(to, link).expect("symlink")
            });
            let err = result.expect_err("refused").to_string();
            assert!(err.contains("is a symlink"), "{err}");
        }
    }
    assert_eq!(read(&other), "other");
    assert_eq!(db_hash(&vault), before);
    no_temp_files(&vault);
}

#[cfg(unix)]
#[test]
fn a_folder_swapped_during_a_build_is_refused() {
    let vault = two_sources();
    let out = vault.dir.path().join("out");
    let elsewhere = vault.dir.path().join("elsewhere");
    std::fs::create_dir(&out).expect("mkdir");
    std::fs::create_dir(&elsewhere).expect("mkdir");
    let file = path(&vault, "out/pack.md");
    let (from, to, moved) = (out.clone(), elsewhere.clone(), path(&vault, "moved"));
    changed(meanwhile(
        &vault,
        &["pack", "build", "merge", "--output", &file],
        move || {
            std::fs::rename(&from, moved).expect("move");
            std::os::unix::fs::symlink(to, from).expect("symlink");
        },
    ));
    assert_eq!(std::fs::read_dir(&elsewhere).expect("dir").count(), 0);
}

/// `--force` asks for whatever file is there to be replaced, so build does not mind that
/// it changed or went away.
#[test]
fn a_forced_build_replaces_the_file_as_it_is_by_then() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    for delete in [false, true] {
        std::fs::write(&file, "mine").expect("seed");
        let theirs = file.clone();
        meanwhile(
            &vault,
            &["pack", "build", "merge", "--output", &file, "--force"],
            move || {
                if delete {
                    std::fs::remove_file(theirs).expect("remove");
                } else {
                    std::fs::write(theirs, "theirs").expect("write");
                }
            },
        )
        .expect("written");
        assert!(read(&file).starts_with("<!-- citadel-pack"));
    }
}

#[test]
fn an_edit_or_removal_during_a_refresh_is_kept() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    vault.write("notes", "n.md", "# Note\n\nmerge rewritten\n");
    ok(&vault, &["sync", "notes"]);
    let stale = read(&file);
    for force in [&["--force"][..], &[]] {
        let mut args = vec!["pack", "refresh", file.as_str()];
        args.extend_from_slice(force);
        std::fs::write(&file, &stale).expect("reset");
        let theirs = file.clone();
        changed(meanwhile(&vault, &args, move || {
            std::fs::write(theirs, "edited meanwhile").expect("write")
        }));
        assert_eq!(read(&file), "edited meanwhile");

        std::fs::write(&file, &stale).expect("reset");
        let gone = file.clone();
        changed(meanwhile(&vault, &args, move || {
            std::fs::remove_file(gone).expect("remove")
        }));
        assert!(!std::path::Path::new(&file).exists(), "not created again");
    }
    no_temp_files(&vault);
}

/// The advice names an option the command that failed has.
#[test]
fn refresh_advises_the_build_that_sets_a_budget() {
    let vault = Vault::new();
    vault.source("docs", &[("a.md", "# Heading\n\ntwo words\n")]);
    let file = path(&vault, "pack.md");
    ok(
        &vault,
        &[
            "pack",
            "build",
            "heading",
            "--max-words",
            "2",
            "--output",
            &file,
        ],
    );
    let advice = "with `citadel pack build ... --max-words N --output <file> --force`";

    vault.sql("UPDATE sections SET word_count = 3");
    let err = fails(&vault, &["pack", "refresh", &file]);
    assert!(err.contains(&format!("raise the budget {advice}")), "{err}");
    let err = fails(&vault, &["pack", "build", "heading", "--max-words", "2"]);
    assert!(err.ends_with("raise --max-words"), "{err}");

    vault.sql("UPDATE sections SET word_count = 1, content_md = printf('%.*c', 17000000, 'a')");
    let err = fails(&vault, &["pack", "refresh", &file]);
    assert!(err.contains(&format!("lower the budget {advice}")), "{err}");
    let err = fails(&vault, &["pack", "build", "heading"]);
    assert!(err.ends_with("lower --max-words"), "{err}");
}

/// A Sync that ends between two reads of one run is not seen by the second.
#[test]
fn check_reads_the_vault_as_it_was_when_it_began() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let db = vault.config().db_path();
    testing::at("sections", move || {
        let conn = crate::db::open_rw_db(&db).expect("db");
        conn.execute_batch("DELETE FROM pages").expect("delete");
    });
    let report = ok(&vault, &["pack", "check", &file]);
    assert!(testing::ran());
    assert!(report.contains("3 current"), "{report}");
}

#[test]
fn build_reads_the_vault_as_it_was_when_it_began() {
    let vault = two_sources();
    let whole = ok(&vault, &["pack", "build", "merge"]);
    let db = vault.config().db_path();
    testing::at("candidate", move || {
        let conn = crate::db::open_rw_db(&db).expect("db");
        conn.execute_batch("DELETE FROM pages").expect("delete");
    });
    assert_eq!(ok(&vault, &["pack", "build", "merge"]), whole);
    assert!(testing::ran());
}

/// The longest name a file system takes is a name a pack can have.
#[test]
fn a_pack_may_have_the_longest_file_name() {
    let vault = two_sources();
    let file = path(&vault, &format!("{}.md", "a".repeat(252)));
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    vault.write("notes", "n.md", "# Note\n\nmerge rewritten\n");
    ok(&vault, &["sync", "notes"]);
    ok(&vault, &["pack", "refresh", &file]);
    ok(&vault, &["pack", "check", &file]);
}

#[test]
fn the_term_limits_hold_for_what_a_manifest_records() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let built = read(&file);
    for (terms, limit) in [
        ("merge ".repeat(65), "at most 64 words"),
        ("m".repeat(4097), "at most 4 KiB"),
    ] {
        let edited = built.replacen("\"terms\":\"merge\"", &format!("\"terms\":\"{terms}\""), 1);
        std::fs::write(&file, edited).expect("edit");
        let err = fails(&vault, &["pack", "refresh", &file, "--force"]);
        assert!(err.contains(limit), "{err}");
    }
}

/// A Page that is gone while its Source stays is missing, and a manifest string is only
/// ever a value.
#[test]
fn a_page_that_is_gone_is_missing_and_a_quote_in_a_manifest_is_only_text() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    vault.sql("DELETE FROM pages WHERE uri = 'n.md'");
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(
        report.contains("missing  notes | Note | n.md\n"),
        "{report}"
    );

    let quoted = read(&file).replace("\"uri\":\"guide.md\"", "\"uri\":\"x' OR '1'='1\"");
    std::fs::write(&file, quoted).expect("edit");
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(
        report.contains("0 current, 0 changed, 0 stale, 3 missing."),
        "{report}"
    );
}

#[test]
fn check_does_not_look_for_better_matches() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    vault.write("notes", "best.md", "# Merge\n\nmerge merge merge\n");
    ok(&vault, &["sync", "notes"]);
    let report = ok(&vault, &["pack", "check", &file]);
    assert!(report.contains("3 current"), "{report}");
}

/// Standard output is the file's bytes: stored text is not escaped on the way there.
#[test]
fn stored_text_reaches_standard_output_as_it_is() {
    let vault = two_sources();
    vault.sql("UPDATE sections SET content_md = 'merge' || char(27) || char(9) || 'text'");
    let printed = ok(&vault, &["pack", "build", "merge"]);
    assert!(printed.contains("merge\u{1b}\ttext"), "{printed:?}");
}

#[test]
fn a_budget_of_0_is_advised_like_any_other() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let none = read(&file).replacen("\"max_words\":3000", "\"max_words\":0", 1);
    std::fs::write(&file, none).expect("edit");
    let err = fails(&vault, &["pack", "refresh", &file, "--force"]);
    assert!(
        err.ends_with(
            "at least 1; raise the budget with \
             `citadel pack build ... --max-words N --output <file> --force`"
        ),
        "{err}"
    );
    let err = fails(&vault, &["pack", "build", "merge", "--max-words", "0"]);
    assert!(err.ends_with("at least 1; raise --max-words"), "{err}");
}

/// `refresh` searches for the manifest's terms; `check` searches for nothing.
#[test]
fn a_manifest_term_with_nothing_to_search_stops_refresh_only() {
    let vault = two_sources();
    let file = path(&vault, "pack.md");
    ok(&vault, &["pack", "build", "merge", "--output", &file]);
    let edited = read(&file).replacen("\"terms\":\"merge\"", "\"terms\":\"merge &\"", 1);
    std::fs::write(&file, edited).expect("edit");
    let err = fails(&vault, &["pack", "refresh", &file, "--force"]);
    assert!(err.contains(&format!("cannot refresh {file}")), "{err}");
    assert!(
        err.contains("the search term '&' holds nothing the index can search for"),
        "{err}"
    );
    let (report, _) = vault.run(&["pack", "check", &file]);
    assert!(report.contains("3 current"), "{report}");
}

/// `same_file` guards the vault database, so an error must not read as "another file".
#[cfg(windows)]
#[test]
fn a_file_nobody_else_may_open_is_still_the_same_file() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("vault.db");
    std::fs::write(&file, "x").expect("write");
    let _held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&file)
        .expect("open for ourselves only");
    assert!(super::same_file(
        &file,
        &dir.path().join(".").join("vault.db")
    ));
}
