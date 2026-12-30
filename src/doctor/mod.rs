//! `citadel doctor`: read-only diagnostics over the installation and vault.

pub mod report;
pub mod running;
pub mod setup;
pub mod version;

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::VaultConfig;
use crate::daemon::supervision::Supervision;
use report::{Check, Report, Section};
use running::ServeProbe;
use setup::{McpEntry, SetupLocation};

/// Inputs doctor reads from its environment, so tests and the CLI can set them.
#[derive(Debug, Clone)]
pub struct DoctorOpts {
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
    pub current_exe: PathBuf,
    pub releases_api_url: String,
    pub serve_url: String,
    pub live_release_check: bool,
    pub in_container: bool,
}

/// What doctor read at one setup location.
struct Inspected {
    loc: SetupLocation,
    skill: setup::SkillState,
    mcp: std::result::Result<Option<McpEntry>, String>,
}

impl Inspected {
    fn http_url(&self) -> Option<&str> {
        self.mcp.as_ref().ok()?.as_ref()?.http_url()
    }
}

/// Probe every distinct URL concurrently.
async fn probe_all(urls: Vec<String>) -> HashMap<String, ServeProbe> {
    let mut set = tokio::task::JoinSet::new();
    for url in urls {
        set.spawn(async move {
            let probe = running::probe_serve(&url).await;
            (url, probe)
        });
    }
    let mut probes = HashMap::new();
    while let Some(joined) = set.join_next().await {
        if let Ok((url, probe)) = joined {
            probes.insert(url, probe);
        }
    }
    probes
}

/// What `command` printed when it succeeded within `limit`. It is ended when it did not.
/// Its stdin is the caller's to set.
fn output_within(command: &mut Command, limit: Duration) -> Option<String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read stdout on its own thread: a child that exits but leaves a grandchild
    // holding the pipe open must not block doctor past the limit.
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = tx.send(stdout.read_to_string(&mut out).ok().map(|_| out));
    });
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
}

/// Run every check and collect the report. Read-only: creates no file or directory
/// (on Windows, PowerShell creates `AppData\Roaming` in a profile without it).
pub async fn run_doctor(config: &VaultConfig, opts: &DoctorOpts) -> Report {
    let current = env!("CARGO_PKG_VERSION");
    let mut checks = Vec::new();

    // Gather what the checks need.
    let service = if opts.in_container {
        None
    } else {
        Some(Supervision::for_vault(config, opts.current_exe.clone()).service())
    };
    let home_is_cwd = opts
        .home
        .as_deref()
        .is_some_and(|home| crate::fsutil::resolves_to_same_path(home, &opts.cwd));
    let inspected: Vec<Inspected> = setup::setup_locations(&opts.cwd, opts.home.as_deref())
        .into_iter()
        .filter(|loc| !(home_is_cwd && loc.scope == crate::setup::agents::SetupScope::Local))
        .map(|loc| Inspected {
            skill: setup::inspect_skill(&loc.skill_path),
            mcp: setup::read_mcp_entry(&loc.mcp_path, loc.mcp_is_toml),
            loc,
        })
        .collect();

    // Network checks run concurrently: the release check and each distinct HTTP URL once.
    let mut urls: Vec<String> = std::iter::once(opts.serve_url.clone())
        .chain(
            inspected
                .iter()
                .filter_map(|i| i.http_url().map(str::to_string)),
        )
        .collect();
    urls.sort();
    urls.dedup();
    let cache_path = config.update_check_path();
    let (latest, probes) = tokio::join!(
        version::latest_release(
            &cache_path,
            &opts.releases_api_url,
            current,
            opts.live_release_check,
        ),
        probe_all(urls),
    );
    let serve_probe = probes
        .get(&opts.serve_url)
        .cloned()
        .unwrap_or(ServeProbe::NotAnswering);
    let http_entry_points_here = inspected
        .iter()
        .any(|i| i.http_url() == Some(opts.serve_url.as_str()));

    // Daemon state feeds a Version row, a Running row and the service row's hint.
    let (daemon_version_rows, daemon_running_row, daemon_running) = if opts.in_container {
        (None, None, false)
    } else {
        match version::gather_daemon_facts(config) {
            Ok(facts) => (
                version::daemon_version_check(current, &facts),
                Some(running::daemon_running_check(
                    facts.status,
                    &config.pid_path(),
                )),
                matches!(facts.status, crate::daemon::DaemonStatus::Running(_)),
            ),
            Err(err) => (
                None,
                Some(
                    Check::fail(
                        Section::Running,
                        "daemon",
                        format!("cannot read daemon state: {err}"),
                    )
                    .with_hint(&format!(
                        "check permissions on {}, then run citadel daemon status",
                        config.pid_path().display()
                    )),
                ),
                false,
            ),
        }
    };

    // Version.
    checks.push(version::cli_version_check(current, &latest));
    checks.extend(daemon_version_rows);
    checks.extend(version::serve_version_check(current, &serve_probe));

    // Running.
    checks.extend(daemon_running_row);
    if let Some(service) = &service {
        checks.extend(running::service_checks(
            service,
            &config.data_dir,
            &opts.current_exe,
            daemon_running,
        ));
        checks.push(running::process_check(
            running::gather_processes().as_deref(),
        ));
    } else {
        checks.push(Check::info(
            Section::Running,
            "container",
            "running in a container: serve is the daemon",
        ));
    }
    checks.push(running::serve_check(
        &opts.serve_url,
        &serve_probe,
        http_entry_points_here,
    ));

    // Setup.
    if home_is_cwd {
        checks.push(Check::info(
            Section::Setup,
            "local scope",
            "local scope skipped: current directory is the home directory",
        ));
    } else {
        checks.push(setup::local_scope_note(&opts.cwd));
    }
    let path_env = std::env::var_os("PATH");
    // Resolve (and version-probe) each distinct stdio command once.
    let mut resolved: HashMap<String, setup::StdioResolution> = HashMap::new();
    for item in &inspected {
        let stdio = match &item.mcp {
            Ok(Some(McpEntry::Stdio { command, .. })) => Some(
                resolved
                    .entry(command.clone())
                    .or_insert_with(|| {
                        setup::resolve_stdio_command(
                            command,
                            path_env.as_deref(),
                            &opts.current_exe,
                        )
                    })
                    .clone(),
            ),
            _ => None,
        };
        let http = item.http_url().and_then(|url| probes.get(url));
        checks.extend(setup::setup_checks(
            &item.loc,
            &item.skill,
            &item.mcp,
            stdio.as_ref(),
            http,
            current,
        ));
    }

    // Data.
    let mut data = format!("data dir {}", config.data_dir.display());
    if !config.data_dir.exists() {
        data.push_str(" (not created yet)");
    }
    checks.push(Check::info(Section::Data, "data dir", data));

    Report { checks }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_awaited_up_to_the_limit() {
        let mut this_program = Command::new(std::env::current_exe().expect("this test program"));
        this_program
            .args(["--list", "no such test"])
            .stdin(Stdio::null());
        let listed = output_within(&mut this_program, Duration::from_secs(10)).expect("output");
        assert!(listed.contains("0 tests"), "{listed}");

        // `sort` waits for the end of its input, which the open pipe never gives.
        let mut waits = Command::new("sort");
        waits.stdin(Stdio::piped());
        assert_eq!(output_within(&mut waits, Duration::from_millis(200)), None);

        let mut missing = Command::new("citadel-no-such-program");
        assert_eq!(output_within(&mut missing, Duration::from_secs(1)), None);
    }
}
