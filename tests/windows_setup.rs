//! `citadel setup` and `citadel doctor` on Windows: skill links without the symlink
//! privilege, and MCP commands named without their `.exe`.
#![cfg(windows)]

use std::path::{Path, PathBuf};

use citadel::doctor::setup::{StdioResolution, resolve_stdio_command};
use citadel::setup::agents::{ActionKind, McpTransport, PlannedAction, SetupPlan};
use citadel::setup::apply_plan;
use citadel::skill::{ROUTER_SKILL_MD, SkillTarget, install_skill_with_dirs};
use tempfile::tempdir;

fn assert_links_to_skill(link: &Path) {
    let meta = std::fs::symlink_metadata(link).expect("link metadata");
    assert!(meta.file_type().is_symlink(), "not a link: {link:?}");
    assert_eq!(
        std::fs::read_to_string(link.join("SKILL.md")).expect("read through link"),
        ROUTER_SKILL_MD
    );
}

/// Fails with os error 1314 without the fallback, unless run elevated or in Developer Mode.
#[test]
fn setup_links_the_skill_and_force_replaces_the_link() {
    let dir = tempdir().expect("dir");
    // A space and an accent, as in many a user's own folder.
    let home = dir.path().join("Zoë Müller");
    std::fs::create_dir(&home).expect("home");
    // Mixed separators.
    let canonical = home.join(".agents/skills/citadel");
    let link = home.join(".claude/skills/citadel");
    let action = |path: PathBuf, kind| PlannedAction {
        path,
        kind,
        exists: false,
        would_overwrite_citadel: false,
    };
    let plan = SetupPlan {
        transport: McpTransport::Stdio,
        actions: vec![
            action(canonical.join("SKILL.md"), ActionKind::WriteSkillFile),
            action(
                link.clone(),
                ActionKind::CreateSkillSymlink {
                    target: canonical.clone(),
                },
            ),
        ],
    };
    apply_plan(&plan, false).expect("setup");
    assert_links_to_skill(&link);

    // Point the link elsewhere: --force must replace the link, not touch what it leads to.
    let other = home.join("other");
    std::fs::rename(&canonical, &other).expect("move skill");
    std::fs::write(other.join("keep.md"), "keep").expect("write keep");
    apply_plan(&plan, true).expect("forced setup over a dangling link");
    assert_links_to_skill(&link);
    assert!(other.join("keep.md").is_file());
}

#[test]
fn global_skill_install_links_and_reinstalls_with_force() {
    let home = tempdir().expect("home");
    let install = |force| {
        install_skill_with_dirs(
            home.path(),
            Some(home.path()),
            None,
            true,
            SkillTarget::Claude,
            force,
        )
    };
    let link = install(false).expect("install").symlinks.remove(0);
    assert_links_to_skill(&link);
    std::fs::remove_dir_all(home.path().join(".agents")).expect("remove skill");
    install(true).expect("forced install over a dangling link");
    assert_links_to_skill(&link);
}

#[test]
fn doctor_finds_commands_named_without_their_extension() {
    let bin = tempdir().expect("bin");
    let exe = bin.path().join("citadel.exe");
    std::fs::write(&exe, "x").expect("write exe");
    let path = Some(bin.path().as_os_str());
    let absolute = bin.path().join("citadel");
    for command in ["citadel", "citadel.exe", absolute.to_str().expect("utf-8")] {
        assert_eq!(
            resolve_stdio_command(command, path, &exe),
            StdioResolution::SameAsDoctor,
            "{command}"
        );
    }

    let other = bin.path().join("doctor.exe");
    std::fs::write(&other, "x").expect("write other");
    // Not a runnable program, so its version is unknown, but it is recognised as Citadel.
    assert_eq!(
        resolve_stdio_command("citadel", path, &other),
        StdioResolution::Citadel {
            path: std::fs::canonicalize(&exe).expect("canonical"),
            version: None
        }
    );

    std::fs::write(bin.path().join("docker.cmd"), "").expect("write cmd");
    assert!(matches!(
        resolve_stdio_command("docker", path, &exe),
        StdioResolution::NotChecked { .. }
    ));

    // A script named `citadel` is never run, and a file without an extension is no program.
    std::fs::remove_file(&exe).expect("remove exe");
    std::fs::write(bin.path().join("citadel"), "x").expect("write bare file");
    assert_eq!(
        resolve_stdio_command("citadel", path, &other),
        StdioResolution::NotFound
    );
    std::fs::write(bin.path().join("citadel.cmd"), "").expect("write cmd");
    assert!(matches!(
        resolve_stdio_command("citadel", path, &other),
        StdioResolution::NotChecked { .. }
    ));
}

#[test]
fn doctor_never_resolves_a_drive_relative_command() {
    let path = std::env::var_os("PATH");
    let exe = std::env::current_exe().expect("current exe");
    // All relative to a current folder, which a project's config must not reach into.
    for command in [
        "C:citadel.exe",
        "C:citadel",
        r"\citadel.exe",
        r".\citadel.exe",
    ] {
        assert_eq!(
            resolve_stdio_command(command, path.as_deref(), &exe),
            StdioResolution::Relative,
            "{command}"
        );
    }
}

#[test]
fn doctor_reads_the_version_of_another_citadel_exe() {
    let bin = tempdir().expect("bin");
    let exe = bin.path().join("citadel.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_citadel"), &exe).expect("copy citadel");
    // Windows scans a new program at its first start, which can outlast doctor's timeout.
    let warmed = std::process::Command::new(&exe)
        .arg("--version")
        .output()
        .expect("run the copy");
    assert!(warmed.status.success(), "{warmed:?}");
    let current = std::env::current_exe().expect("current exe");
    assert_eq!(
        resolve_stdio_command("citadel", Some(bin.path().as_os_str()), &current),
        StdioResolution::Citadel {
            path: std::fs::canonicalize(&exe).expect("canonical"),
            version: Some(env!("CARGO_PKG_VERSION").to_string())
        }
    );
}

#[test]
fn doctor_never_reaches_for_a_command_on_another_computer() {
    let exe = std::env::current_exe().expect("current exe");
    // Even looking for such a file signs the user in to the server it names.
    for command in [
        r"\\server.invalid\share\citadel.exe",
        "//server.invalid/share/citadel",
        r"\\?\UNC\server.invalid\share\citadel.exe",
        r"\\.\pipe\citadel.exe",
    ] {
        assert_eq!(
            resolve_stdio_command(command, None, &exe),
            StdioResolution::NotChecked {
                path: PathBuf::from(command)
            },
            "{command}"
        );
    }
}

#[test]
fn a_global_install_goes_to_userprofile() {
    let profile = tempdir().expect("profile");
    let elsewhere = tempdir().expect("elsewhere");
    let data = tempdir().expect("data");
    let project = tempdir().expect("project");
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_citadel"))
            .args(args)
            .env("USERPROFILE", profile.path())
            .env("HOME", elsewhere.path())
            // A scratch profile has no `AppData`, so Citadel would find no data folder.
            .env("CITADEL_HOME", data.path())
            .env("CITADEL_NO_UPDATE_CHECK", "1")
            .env_remove("CITADEL_CONTAINER")
            .current_dir(project.path())
            .output()
            .expect("run citadel")
    };
    // Every Windows profile has it, and the PowerShell that doctor starts creates it where
    // it is missing.
    std::fs::create_dir_all(profile.path().join("AppData/Roaming")).expect("app data");
    let old = profile.path().join(".claude/skills/citadel");
    std::fs::create_dir_all(&old).expect("old skill dir");
    std::fs::write(old.join("SKILL.md"), "old skill").expect("old skill");

    // Look before writing: should `USERPROFILE` ever be ignored, the install would write into
    // somebody's real home folder.
    let out = run(&["doctor", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    let slashed = |text: &str| text.replace('\\', "/");
    let expected = slashed(&old.to_string_lossy());
    assert!(
        report["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .filter_map(|row| row["detail"].as_str())
            .any(|detail| slashed(detail).contains(&expected)),
        "doctor does not look into {expected}: {report}"
    );

    let out = run(&[
        "skill", "install", "--global", "--target", "claude", "--force",
    ]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        profile
            .path()
            .join(".agents/skills/citadel/SKILL.md")
            .is_file()
    );
    let stray: Vec<_> = std::fs::read_dir(elsewhere.path()).expect("read").collect();
    assert!(stray.is_empty(), "written below HOME: {stray:?}");
}
