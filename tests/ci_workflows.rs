use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

fn read_repo_file(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("expected {} to exist and be readable: {e}", path.display()))
}

#[test]
fn ci_workflow_runs_the_checks_gate_on_prs() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    for needle in [
        "pull_request",
        "branches: [main]",
        "ubuntu-latest",
        "macos-latest",
        "cargo fmt --check",
        "cargo clippy --all-targets --locked -- -D warnings",
        "cargo test --locked",
        "cargo clippy --all-targets --locked --no-default-features -- -D warnings",
        "cargo test --locked --no-default-features",
        "contents: read",
        // Ubuntu 23.10+ blocks the user namespaces Chrome's sandbox needs; the
        // render_js tests keep the sandbox on, so CI lifts that restriction.
        "kernel.apparmor_restrict_unprivileged_userns=0",
    ] {
        assert!(ci.contains(needle), "ci.yml must contain {needle:?}");
    }
    assert!(
        !ci.contains("write"),
        "ci.yml must not grant write permissions"
    );
}

/// The only required status check is the `ci-ok` aggregate, so the job layout can change without
/// touching the ruleset. GitHub counts a skipped required check as passed, so `ci-ok` must always
/// run and fail itself when any job it needs failed or was cancelled. `test-macos` runs beside it:
/// GitHub can take 15 minutes to find a macOS runner, or never find one.
#[test]
fn ci_workflow_gates_merges_through_one_aggregate_job() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    for needle in [
        "  ci-ok:",
        "  test-macos:",
        "needs: [changes, lint, test, test-lite, lint-windows, test-windows]",
        "if: always()",
        "contains(needs.*.result, 'failure')",
        "contains(needs.*.result, 'cancelled')",
    ] {
        assert!(ci.contains(needle), "ci.yml must contain {needle:?}");
    }
}

/// What fails on Windows must not merge: both jobs run there, and neither may fail quietly.
#[test]
fn windows_is_linted_and_tested_before_a_merge() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    for (job, commands) in [
        (
            "lint-windows",
            &[
                "cargo clippy --all-targets --locked -- -D warnings",
                "cargo clippy --all-targets --locked --no-default-features -- -D warnings",
            ][..],
        ),
        ("test-windows", &["cargo test --locked"][..]),
    ] {
        let (_, rest) = ci
            .split_once(&format!("\n  {job}:\n"))
            .unwrap_or_else(|| panic!("ci.yml must define the job {job}"));
        // Up to the next job's key, or the comment above it.
        let body: Vec<&str> = rest
            .lines()
            .take_while(|line| line.is_empty() || line.starts_with("    "))
            .map(str::trim)
            .collect();
        let conditions: Vec<&str> = body
            .iter()
            .map(|line| line.trim_start_matches("- "))
            .filter(|line| line.starts_with("if:"))
            .collect();
        assert_eq!(
            conditions,
            ["if: needs.changes.outputs.code == 'true'"],
            "{job} must run whenever code changes"
        );
        assert!(body.contains(&"needs: changes"), "{job} must need changes");
        assert!(
            body.contains(&"runs-on: windows-latest"),
            "{job} must run on Windows"
        );
        assert!(
            !body.iter().any(|line| line.contains("continue-on-error")),
            "{job} must block"
        );
        for command in commands {
            let step = format!("- run: {command}");
            assert!(body.contains(&step.as_str()), "{job} must run {command:?}");
        }
    }
}

/// A `git diff` that fails must end the step: behind `!` its failure would read as "no code
/// changed", skip every Rust job and leave `ci-ok` green. An empty list runs them.
#[test]
fn ci_workflow_does_not_read_a_failed_diff_as_prose() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    assert!(
        ci.lines()
            .any(|line| line.trim() == "changed=$(git diff --name-only HEAD^1 HEAD)"),
        "git diff must be a plain assignment, so `bash -e` sees it fail"
    );
    assert!(
        ci.contains(r#"[ -n "$changed" ]"#),
        "an empty list must run the Rust jobs"
    );
}

/// A hung Windows job would otherwise hold a runner for GitHub's six hours.
#[test]
fn windows_jobs_have_a_time_limit() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    for job in ["lint-windows", "test-windows"] {
        let header = format!(
            "  {job}:\n    needs: changes\n    if: needs.changes.outputs.code == 'true'\n    \
             runs-on: windows-latest\n    timeout-minutes: 30\n"
        );
        assert!(ci.contains(&header), "{job} must have timeout-minutes: 30");
    }
}

/// The repository's Actions cache is near its 10 GB limit: only main saves caches (PRs restore
/// from main), and line-tables-only debug info keeps target/ small while panics keep file:line.
#[test]
fn ci_workflow_keeps_the_cache_small() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    assert!(ci.contains("CARGO_PROFILE_DEV_DEBUG: line-tables-only"));
    let caches = ci.matches("Swatinem/rust-cache@").count();
    let main_only = ci
        .matches("save-if: ${{ github.ref == 'refs/heads/main' }}")
        .count();
    assert!(
        caches > 0 && caches == main_only,
        "every rust-cache step must save on main only"
    );
}

/// The `.rs` files below `dir`, tests included.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").path())
        .flat_map(|path| {
            if path.is_dir() {
                rust_files(&path)
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                vec![path]
            } else {
                Vec::new()
            }
        })
        .collect()
}

/// A PR that only touches prose skips the Rust jobs. The list names the prose, so a new file
/// under `Docs/` runs them until it is added. README.md, Docs/SPEC.md, the Dockerfile, the
/// Makefile, src/skill/SKILL.md and the workflows are read by tests or compiled in.
#[test]
fn ci_workflow_skips_rust_jobs_only_for_prose_only_prs() {
    let ci = read_repo_file(".github/workflows/ci.yml");
    let pattern = ci
        .lines()
        .find_map(|l| l.split_once("DOCS_ONLY: ").map(|(_, p)| p.trim()))
        .expect("ci.yml must define the DOCS_ONLY path pattern");
    let prose = Regex::new(pattern.trim_matches('\'')).expect("DOCS_ONLY pattern");

    for path in [
        "Docs/PRD.md",
        "Docs/adr/0001-database-sync-claim.md",
        "Docs/assets/logo/README.md",
        "AGENTS.md",
        "CONTEXT.md",
    ] {
        assert!(prose.is_match(path), "{path} is prose");
    }
    for path in [
        "Docs/SPEC.md",
        "Docs/a-new-file.md",
        "README.md",
        "Dockerfile",
        "Makefile",
        "src/skill/SKILL.md",
        "src/skill/AGENTS.md",
        ".github/workflows/ci.yml",
    ] {
        assert!(!prose.is_match(path), "{path} must run the Rust jobs");
    }
    assert!(
        !ci.contains("paths-ignore"),
        "paths-ignore leaves required checks pending forever"
    );

    // No file the code or a test embeds counts as prose.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("repo root");
    let embed = Regex::new(r#"include_(?:str|bytes)!\("([^"]+)"\)"#).expect("embed pattern");
    let mut embedded = 0;
    for file in ["src", "tests"]
        .iter()
        .flat_map(|dir| rust_files(&root.join(dir)))
    {
        let code = fs::read_to_string(&file).expect("read source");
        for found in embed.captures_iter(&code) {
            let path = file.parent().expect("parent").join(&found[1]);
            let path = path.canonicalize().expect("embedded file");
            let path = path.strip_prefix(&root).expect("a file of the repo");
            let path = path.to_string_lossy().replace('\\', "/");
            assert!(
                !prose.is_match(&path),
                "{path} is embedded in {}",
                file.display()
            );
            embedded += 1;
        }
    }
    assert!(embedded > 0, "no embedded file found");
}

#[test]
fn release_workflow_matches_update_asset_contract() {
    let rel = read_repo_file(".github/workflows/release.yml");
    for needle in [
        "'v[0-9]+.[0-9]+.[0-9]+'",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "ubuntu-22.04",
        "ubuntu-22.04-arm",
        "cargo build --release --locked --target",
        "citadel-$GITHUB_REF_NAME-$target.tar.gz",
        "-C \"target/$target/release\" citadel",
        "sha256sum *.tar.gz > checksums.sha256",
        "gh release create",
        "contents: write",
    ] {
        assert!(rel.contains(needle), "release.yml must contain {needle:?}");
    }
    assert!(
        rel.contains("GITHUB_REF_NAME") && rel.contains("cargo metadata"),
        "release.yml must guard tag == v<Cargo.toml version>"
    );
    assert!(!rel.contains("windows"), "Windows is out of scope");
    assert_eq!(
        rel.matches("os: macos-latest").count(),
        1,
        "both macOS targets share one job: each macOS runner is another wait in the queue"
    );
    assert!(
        !rel.contains("'v*'"),
        "a pre-release tag like v1.0.0-rc.1 must not publish a Latest release"
    );
}

#[test]
fn readme_prebuilt_install_works_on_a_fresh_mac() {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains("mkdir -p ~/.local/bin"),
        "README must create ~/.local/bin before installing into it"
    );
    assert!(
        readme.contains("sha256sum -c --ignore-missing checksums.sha256"),
        "README must show the Linux checksum command"
    );
}

/// The prebuilt install resolves the latest release itself, so a release never leaves the
/// README pointing at an old version.
#[test]
fn readme_install_resolves_the_latest_release() {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains(
            "V=$(curl -fsSLo /dev/null -w '%{url_effective}' \
             https://github.com/mberetvas/citadel/releases/latest)"
        ),
        "README.md must look up the latest release tag"
    );
    assert!(
        !readme
            .lines()
            .any(|line| line.trim_start().starts_with("V=v")),
        "README.md must not hard-code a release tag"
    );
}

/// A moved tag or branch ref could swap the code an action runs, so every action is pinned to
/// a full commit SHA.
fn assert_actions_pinned_to_sha(workflow: &str, name: &str) {
    for line in workflow.lines() {
        let Some(rest) = line
            .trim_start()
            .trim_start_matches("- ")
            .strip_prefix("uses:")
        else {
            continue;
        };
        let target = rest.split('#').next().unwrap_or_default().trim();
        let sha = target.rsplit_once('@').map(|(_, r)| r).unwrap_or_default();
        assert!(
            sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()),
            "{name}: `{target}` must be pinned to a full 40-hex commit SHA"
        );
    }
    assert!(
        workflow.contains("persist-credentials: false"),
        "{name}: checkout must not keep the token in .git/config"
    );
}

#[test]
fn workflows_pin_actions_and_drop_checkout_credentials() {
    assert_actions_pinned_to_sha(&read_repo_file(".github/workflows/ci.yml"), "ci.yml");
    assert_actions_pinned_to_sha(
        &read_repo_file(".github/workflows/release.yml"),
        "release.yml",
    );
}

/// Only commits on main are released, and each release carries a build provenance attestation.
#[test]
fn release_workflow_builds_from_main_and_attests_provenance() {
    let rel = read_repo_file(".github/workflows/release.yml");
    for needle in [
        "verify-on-main",
        "fetch-depth: 0",
        "git merge-base --is-ancestor \"$GITHUB_SHA\" origin/main",
        "actions/attest-build-provenance@",
        "subject-path: '*.tar.gz'",
        "id-token: write",
        "attestations: write",
    ] {
        assert!(rel.contains(needle), "release.yml must contain {needle:?}");
    }
}

/// No release ships a Cargo.lock with a known RustSec vulnerability: the audit gates the build.
#[test]
fn release_workflow_audits_dependencies_before_building() {
    let rel = read_repo_file(".github/workflows/release.yml");
    for needle in [
        "  audit:",
        "needs: [verify-on-main, audit]",
        "cargo install cargo-audit --version",
        "--locked",
        "cargo audit",
    ] {
        assert!(rel.contains(needle), "release.yml must contain {needle:?}");
    }
}

/// An audit exception is a dated decision, not a silent skip: every advisory ignored in
/// .cargo/audit.toml carries a reason and a review date in the comment block above it.
#[test]
fn audit_exceptions_carry_a_reason_and_review_date() {
    let cfg = read_repo_file(".cargo/audit.toml");
    let lines: Vec<&str> = cfg.lines().collect();
    let mut ids = 0;
    for (i, line) in lines.iter().enumerate() {
        let Some(id) = line
            .trim()
            .trim_end_matches(',')
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .filter(|s| s.starts_with("RUSTSEC-"))
        else {
            continue;
        };
        ids += 1;
        let comments: Vec<&str> = lines[..i]
            .iter()
            .rev()
            .take_while(|l| l.trim_start().starts_with('#'))
            .copied()
            .collect();
        assert!(
            comments.iter().any(|l| l.contains("Reason:")),
            "{id}: add a `# Reason:` comment above it"
        );
        assert!(
            comments.iter().any(|l| {
                l.split("Review by: ").nth(1).is_some_and(|d| {
                    let d = d.trim();
                    d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-'
                })
            }),
            "{id}: add a `# Review by: YYYY-MM-DD` comment above it"
        );
    }
    assert!(
        ids > 0,
        ".cargo/audit.toml ignores no advisory: delete the file instead"
    );
}

/// .cargo/audit.toml is committed, so the container build cleans up only the vendoring files
/// it writes, and git ignores only those.
#[test]
fn container_build_keeps_the_committed_audit_config() {
    let makefile = read_repo_file("Makefile");
    assert!(
        makefile.contains("rm -rf vendor .cargo/config.toml"),
        "Makefile must remove only vendor/ and .cargo/config.toml"
    );
    assert!(
        !makefile.contains("rm -rf vendor .cargo'"),
        "Makefile must not delete the whole .cargo/ directory"
    );
    let gitignore = read_repo_file(".gitignore");
    assert!(
        gitignore.lines().any(|l| l.trim() == ".cargo/config.toml")
            && !gitignore.lines().any(|l| l.trim() == ".cargo/"),
        ".gitignore must ignore .cargo/config.toml, not all of .cargo/"
    );
}
