//! End-to-end checks of `citadel doctor` against a throwaway home and project directory.

use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::{TempDir, tempdir};

struct Env {
    tmp: TempDir,
    home: PathBuf,
    data: PathBuf,
    project: PathBuf,
}

fn env() -> Env {
    let tmp = tempdir().expect("tempdir");
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&project).expect("project");
    // Every Windows profile has it, and the PowerShell that lists processes creates it
    // where it is missing.
    #[cfg(windows)]
    std::fs::create_dir_all(home.join("AppData/Roaming")).expect("app data");
    Env {
        data: tmp.path().join("data"),
        home,
        project,
        tmp,
    }
}

fn doctor(env: &Env, args: &[&str]) -> Output {
    doctor_with(env, &env.project, &[], args)
}

/// Run doctor in `cwd` with extra environment variables.
fn doctor_with(env: &Env, cwd: &Path, vars: &[(&str, &OsStr)], args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_citadel"));
    cmd.arg("doctor")
        .args(args)
        .env("HOME", &env.home)
        // Where Windows keeps the home folder.
        .env("USERPROFILE", &env.home)
        .env("CITADEL_HOME", &env.data)
        .env("CITADEL_NO_UPDATE_CHECK", "1")
        .env_remove("CITADEL_CONTAINER")
        .current_dir(cwd);
    for (key, value) in vars {
        cmd.env(key, value);
    }
    cmd.output().expect("run citadel doctor")
}

/// Parse `--json` output and check that every warn/fail row carries a hint.
fn checks(out: &Output) -> Vec<serde_json::Value> {
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let rows = json["checks"].as_array().expect("checks").clone();
    for row in &rows {
        if matches!(row["status"].as_str(), Some("warn" | "fail")) {
            assert!(
                row["hint"].as_str().is_some_and(|h| !h.is_empty()),
                "warn/fail row without hint: {row}"
            );
        }
    }
    rows
}

fn str_of<'a>(row: &'a serde_json::Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

/// Rows of the Setup section for the local scope (not the `local scope` note).
fn local_rows(rows: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    rows.iter()
        .filter(|r| str_of(r, "section") == "setup" && str_of(r, "name") != "local scope")
        .filter(|r| str_of(r, "detail").contains(" local "))
        .collect()
}

/// Write an executable shell script.
#[cfg(unix)]
fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

#[cfg(unix)]
/// `PATH` with `dir` in front of the inherited one.
fn path_with(dir: &Path) -> OsString {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(std::env::split_paths(&inherited));
    std::env::join_paths(dirs).expect("join PATH")
}

#[cfg(unix)]
fn claude_local_mcp(rows: &[serde_json::Value]) -> &serde_json::Value {
    rows.iter()
        .find(|r| {
            str_of(r, "name") == "mcp" && str_of(r, "detail").starts_with("Claude Code  local")
        })
        .unwrap_or_else(|| panic!("no Claude Code local mcp row: {rows:?}"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Every file and folder below `dir`, sorted.
fn below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(below(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

/// Ends the server when the test ends, however it ends.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `citadel serve` with a vault of its own.
fn serve(env: &Env) -> Server {
    Server(
        Command::new(env!("CARGO_BIN_EXE_citadel"))
            .args(["serve", "--bind", "127.0.0.1:0"])
            .env("CITADEL_HOME", env.tmp.path().join("served"))
            .env("CITADEL_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn citadel serve"),
    )
}

/// How long a test keeps asking: a busy machine can take more than `doctor` waits for the
/// process list.
const PATIENCE: Duration = Duration::from_secs(90);

/// Run `doctor` until its `processes` row lists a server.
fn wait_for_processes_row(env: &Env, vars: &[(&str, &OsStr)]) {
    if citadel::update::is_running_in_container() {
        eprintln!("skipped: doctor leaves the processes row out in a container");
        return;
    }
    let deadline = Instant::now() + PATIENCE;
    loop {
        let rows = checks(&doctor_with(env, &env.project, vars, &["--json"]));
        let row = rows
            .iter()
            .find(|r| str_of(r, "name") == "processes")
            .expect("processes row");
        let detail = str_of(row, "detail");
        if lists_the_server(detail) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the processes row never got right: {detail}"
        );
    }
}

fn lists_the_server(detail: &str) -> bool {
    !detail.starts_with("could not") && !detail.contains(", 0 serve")
}

// Only a real run shows that the command for the process list works.
#[test]
fn doctor_sees_a_server_that_runs() {
    let env = env();
    let _server = serve(&env);
    wait_for_processes_row(&env, &[]);
}

// PowerShell 7 puts its own module folders first in `PSModulePath`, and Windows PowerShell,
// which lists the processes, cannot load those.
#[cfg(windows)]
#[test]
fn doctor_lists_processes_whatever_module_path_it_inherits() {
    let env = env();
    let modules = env.tmp.path().join("modules");
    let module = modules.join("CimCmdlets");
    std::fs::create_dir_all(&module).expect("module dir");
    std::fs::write(
        module.join("CimCmdlets.psd1"),
        "@{ ModuleVersion = '99.0'; RootModule = 'CimCmdlets.psm1'; \
         CmdletsToExport = @(); FunctionsToExport = @('Get-CimInstance') }",
    )
    .expect("write manifest");
    std::fs::write(module.join("CimCmdlets.psm1"), "throw 'broken module'").expect("write module");
    // A module that does not load gives no list. The server runs so that an empty list
    // cannot pass either.
    let _server = serve(&env);
    wait_for_processes_row(&env, &[("PSModulePath", modules.as_os_str())]);
}

#[test]
fn doctor_on_fresh_home_creates_nothing() {
    let env = env();
    let before = below(&env.home);
    let out = doctor(&env, &["--json"]);
    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(!checks(&out).is_empty());
    assert!(!Path::new(&env.data).exists(), "data dir was created");
    assert!(!env.project.join(".mcp.json").exists());
    assert_eq!(below(&env.home), before, "doctor changed the home folder");
}

#[test]
fn doctor_in_container_skips_daemon_service_and_processes() {
    let env = env();
    let out = doctor_with(
        &env,
        &env.project,
        &[("CITADEL_CONTAINER", OsStr::new("1"))],
        &["--json"],
    );
    let rows = checks(&out);
    for row in &rows {
        let name = str_of(row, "name");
        assert!(
            !name.starts_with("daemon") && name != "service" && name != "processes",
            "unexpected row in container mode: {row}"
        );
    }
    assert!(
        rows.iter()
            .any(|r| str_of(r, "detail") == "running in a container: serve is the daemon"),
        "container note missing: {rows:?}"
    );
}

// Git Bash sets `HOME` and PowerShell does not: both must mean the same home folder.
#[cfg(windows)]
#[test]
fn the_home_folder_is_userprofile_whatever_home_says() {
    let env = env();
    // `doctor` names a folder only where something is set up.
    let skill = env.home.join(".agents/skills/citadel");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(skill.join("SKILL.md"), "old").expect("write skill");
    let elsewhere = env.tmp.path().join("elsewhere");
    let out = doctor_with(
        &env,
        &env.project,
        &[("HOME", elsewhere.as_os_str())],
        &["--json"],
    );
    let rows = checks(&out);
    let home = env.home.display().to_string();
    assert!(
        rows.iter().any(|r| str_of(r, "detail").contains(&home)),
        "no row names {home}: {rows:?}"
    );
}

#[test]
fn doctor_with_home_as_cwd_skips_local_scope() {
    let env = env();
    let out = doctor_with(&env, &env.home, &[], &["--json"]);
    let rows = checks(&out);
    assert!(
        local_rows(&rows).is_empty(),
        "local rows present: {:?}",
        local_rows(&rows)
    );
    assert!(
        rows.iter().any(|r| str_of(r, "detail")
            == "local scope skipped: current directory is the home directory"),
        "skip note missing: {rows:?}"
    );
    // Sanity: the same check sees local rows when run from the project.
    let rows = checks(&doctor(&env, &["--json"]));
    assert!(!local_rows(&rows).is_empty());
}

#[cfg(unix)]
#[test]
fn doctor_never_runs_a_relative_stdio_command() {
    let env = env();
    let marker = env.tmp.path().join("relative-ran");
    script(
        &env.project.join("x"),
        &format!("touch '{}'", marker.display()),
    );
    std::fs::write(
        env.project.join(".mcp.json"),
        r#"{"mcpServers":{"citadel":{"command":"./x","args":["mcp"]}}}"#,
    )
    .expect("write .mcp.json");
    let rows = checks(&doctor(&env, &["--json"]));
    assert!(!marker.exists(), "doctor ran ./x");
    let mcp = claude_local_mcp(&rows);
    assert_eq!(str_of(mcp, "status"), "info", "{mcp}");
    assert!(str_of(mcp, "detail").contains("not checked"), "{mcp}");
}

#[cfg(unix)]
#[test]
fn doctor_does_not_run_docker_from_a_stdio_entry() {
    let env = env();
    let tmp = env.tmp.path().to_path_buf();
    let bin = tmp.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let marker = tmp.join("docker-ran");
    script(
        &bin.join("docker"),
        &format!("touch '{}'\necho 'citadel 0.0.1'", marker.display()),
    );
    std::fs::write(
        env.project.join(".mcp.json"),
        r#"{"mcpServers":{"citadel":{"command":"docker","args":["exec","-i","citadel","citadel","mcp"]}}}"#,
    )
    .expect("write .mcp.json");
    let path = path_with(&bin);
    let out = doctor_with(&env, &env.project, &[("PATH", &path)], &["--json"]);
    let rows = checks(&out);
    assert!(!marker.exists(), "doctor ran docker");
    let mcp = claude_local_mcp(&rows);
    assert_eq!(str_of(mcp, "status"), "info", "{mcp}");
    assert!(
        str_of(mcp, "detail").contains("version not checked"),
        "{mcp}"
    );
    assert!(mcp["hint"].is_null(), "{mcp}");
}

#[test]
fn doctor_fails_on_broken_mcp_config() {
    let env = env();
    std::fs::write(env.project.join(".mcp.json"), "{not json").expect("write");
    let out = doctor(&env, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains('✗'), "{}", text(&out.stdout));
    assert!(text(&out.stderr).contains("doctor check(s) failed"));
}

#[test]
fn doctor_text_has_all_sections() {
    let env = env();
    let out = doctor(&env, &[]);
    let stdout = text(&out.stdout);
    for section in ["Version", "Running", "Setup", "Data"] {
        assert!(stdout.contains(section), "missing {section}:\n{stdout}");
    }
}

#[test]
fn doctor_prints_no_update_notice() {
    let env = env();
    let out = doctor(&env, &[]);
    assert!(!text(&out.stderr).contains("Update available"));
}
