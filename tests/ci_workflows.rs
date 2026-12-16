use std::fs;
use std::path::PathBuf;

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
        "citadel-$GITHUB_REF_NAME-${{ matrix.target }}.tar.gz",
        "-C target/${{ matrix.target }}/release citadel",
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
