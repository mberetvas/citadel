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
        assert_eq!(std::fs::read_to_string(&file).expect("pack"), before);
        assert!(!std::path::Path::new(&path(&vault, "nowhere")).exists());
    }
}
