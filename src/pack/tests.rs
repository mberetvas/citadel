//! `citadel pack` through the CLI.

use super::testing::Vault;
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
    ] {
        std::fs::write(&file, text).expect("write");
        for command in ["check", "refresh"] {
            let err = fails(&vault, &["pack", command, &file]);
            assert!(err.contains(expected), "{err}");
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
