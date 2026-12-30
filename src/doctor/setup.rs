//! Setup checks: where the Citadel skill and MCP entry are configured per agent and scope.
//!
//! Read-only: nothing here creates or modifies a file.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::report::{Check, Section};
use super::running::ServeProbe;
use crate::programs::candidates;
use crate::setup::agents::{AgentKind, SetupScope, agent_mcp_config, agent_skill_path};
use crate::setup::merge::{json_citadel_entry, toml_citadel_entry};
use crate::skill::ROUTER_SKILL_MD;

const AGENTS: [AgentKind; 3] = [AgentKind::Claude, AgentKind::Agy, AgentKind::Codex];
const VERSION_TIMEOUT: Duration = Duration::from_secs(2);

/// Where one agent keeps its Citadel skill and MCP entry in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupLocation {
    pub agent: AgentKind,
    pub scope: SetupScope,
    /// The last skill target: the symlink where one exists, else the `SKILL.md` file.
    pub skill_path: PathBuf,
    pub mcp_path: PathBuf,
    pub mcp_is_toml: bool,
}

/// Every agent x scope location; global ones only when `home` is known.
pub fn setup_locations(cwd: &Path, home: Option<&Path>) -> Vec<SetupLocation> {
    let mut out = Vec::new();
    for (scope, base) in [(SetupScope::Local, Some(cwd)), (SetupScope::Global, home)] {
        let Some(base) = base else { continue };
        for agent in AGENTS {
            let skill_path = agent_skill_path(agent, scope, base);
            let mcp = agent_mcp_config(agent, scope, base);
            if let (Some(skill_path), Some((mcp_path, mcp_is_toml))) = (skill_path, mcp) {
                out.push(SetupLocation {
                    agent,
                    scope,
                    skill_path,
                    mcp_path,
                    mcp_is_toml,
                });
            }
        }
    }
    out
}

/// What is installed at a skill path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillState {
    Missing,
    Present {
        path: PathBuf,
        link_target: Option<PathBuf>,
        outdated: bool,
    },
    Dangling {
        path: PathBuf,
        link_target: PathBuf,
    },
}

/// Inspect the skill at `path` (a `SKILL.md` file or a directory symlink holding one).
pub fn inspect_skill(path: &Path) -> SkillState {
    let Ok(link_meta) = std::fs::symlink_metadata(path) else {
        return SkillState::Missing;
    };
    let link_target = if link_meta.file_type().is_symlink() {
        std::fs::read_link(path).ok()
    } else {
        None
    };
    let Ok(meta) = std::fs::metadata(path) else {
        return SkillState::Dangling {
            path: path.to_path_buf(),
            link_target: link_target.unwrap_or_default(),
        };
    };
    let file = if meta.is_dir() {
        path.join("SKILL.md")
    } else {
        path.to_path_buf()
    };
    let outdated = std::fs::read_to_string(file).map_or(true, |text| text != ROUTER_SKILL_MD);
    SkillState::Present {
        path: path.to_path_buf(),
        link_target,
        outdated,
    }
}

/// The `citadel` MCP server entry of an agent config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpEntry {
    Stdio { command: String, args: Vec<String> },
    Http { url: String },
}

impl McpEntry {
    /// The URL of an HTTP entry.
    pub fn http_url(&self) -> Option<&str> {
        match self {
            Self::Http { url } => Some(url),
            Self::Stdio { .. } => None,
        }
    }
}

/// Read the `citadel` entry: `Ok(None)` for a missing or empty file or no entry,
/// `Err(message)` when the file does not parse.
pub fn read_mcp_entry(path: &Path, toml: bool) -> std::result::Result<Option<McpEntry>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let server = if toml {
        toml_server(&raw)?
    } else {
        json_server(&raw)?
    };
    let Some(server) = server else {
        return Ok(None);
    };
    match (server.url, server.command) {
        (Some(url), _) => Ok(Some(McpEntry::Http { url })),
        (None, Some(command)) => Ok(Some(McpEntry::Stdio {
            command,
            args: server.args,
        })),
        (None, None) => Err("citadel entry has neither `command` nor `url`".to_string()),
    }
}

/// The string fields of a `citadel` entry, before deciding its transport.
struct RawServer {
    url: Option<String>,
    command: Option<String>,
    args: Vec<String>,
}

impl RawServer {
    /// Build from a field getter and the `args` array items, whatever the config format.
    fn new<'a>(
        text: impl Fn(&str) -> Option<&'a str>,
        args: impl Iterator<Item = Option<&'a str>>,
    ) -> Self {
        Self {
            url: text("url").map(str::to_string),
            command: text("command").map(str::to_string),
            args: args.flatten().map(str::to_string).collect(),
        }
    }
}

fn json_server(raw: &str) -> std::result::Result<Option<RawServer>, String> {
    let root: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    if !root.is_object() {
        return Err("config is not a JSON object".to_string());
    }
    let Some(server) = json_citadel_entry(&root) else {
        return Ok(None);
    };
    let args = server.get("args").and_then(|v| v.as_array());
    Ok(Some(RawServer::new(
        |key| server.get(key).and_then(|v| v.as_str()),
        args.into_iter().flatten().map(|v| v.as_str()),
    )))
}

fn toml_server(raw: &str) -> std::result::Result<Option<RawServer>, String> {
    let doc: toml_edit::DocumentMut = raw
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let Some(server) = toml_citadel_entry(&doc) else {
        return Ok(None);
    };
    let args = server.get("args").and_then(|v| v.as_array());
    Ok(Some(RawServer::new(
        |key| server.get(key).and_then(|v| v.as_str()),
        args.into_iter().flatten().map(|v| v.as_str()),
    )))
}

/// Where a stdio MCP command points, relative to the running doctor binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdioResolution {
    /// A bare name not on `PATH`, or an absolute path that does not exist.
    NotFound,
    SameAsDoctor,
    /// A `citadel` binary other than this one; `version` is `None` when
    /// `--version` timed out, failed or printed something unexpected.
    Citadel {
        path: PathBuf,
        version: Option<String>,
    },
    /// Resolves to a program doctor does not run (`docker`, a wrapper script…).
    NotChecked {
        path: PathBuf,
    },
    /// A relative path such as `./x`: never resolved or run.
    Relative,
}

/// Whether `found` is named as Citadel's own program on this system.
fn is_named_citadel(found: &Path) -> bool {
    found.file_name().is_some_and(|name| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case("citadel.exe")
        } else {
            name == "citadel"
        }
    })
}

/// Whether `path` names a server or a device rather than a drive; never so off Windows.
fn is_off_this_computer(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

/// Resolve `command` (absolute, or a bare name searched on the absolute
/// directories of `path_env`) as the system would start it, and compare it with
/// `current_exe`.
///
/// Doctor only runs `--version` on a file named `citadel` (`citadel.exe` on
/// Windows), reached by a bare name or an absolute path; it never runs any
/// other program named in an agent config, and never looks for one on a server
/// or a device.
pub fn resolve_stdio_command(
    command: &str,
    path_env: Option<&OsStr>,
    current_exe: &Path,
) -> StdioResolution {
    let as_written = Path::new(command);
    let absolute = as_written.is_absolute();
    // A drive without a root (`C:x`) is relative to that drive's current folder.
    let has_path = command.contains(['/', std::path::MAIN_SEPARATOR])
        || matches!(as_written.components().next(), Some(Component::Prefix(_)));
    if !absolute && has_path {
        return StdioResolution::Relative;
    }
    // Before any file access: looking up a file on a server signs the user in to it.
    if absolute && is_off_this_computer(as_written) {
        return StdioResolution::NotChecked {
            path: as_written.to_path_buf(),
        };
    }
    let found = if absolute {
        candidates(as_written).into_iter().find(|p| p.exists())
    } else {
        path_env.and_then(|paths| {
            std::env::split_paths(paths)
                .filter(|dir| dir.is_absolute())
                .flat_map(|dir| candidates(&dir.join(command)))
                .find(|candidate| candidate.is_file())
        })
    };
    let Some(found) = found else {
        return StdioResolution::NotFound;
    };
    let Ok(resolved) = std::fs::canonicalize(&found) else {
        return StdioResolution::NotFound;
    };
    if crate::fsutil::same_path(&resolved, current_exe) {
        return StdioResolution::SameAsDoctor;
    }
    if !is_named_citadel(&found) {
        return StdioResolution::NotChecked { path: resolved };
    }
    let version = binary_version(&resolved);
    StdioResolution::Citadel {
        path: resolved,
        version,
    }
}

/// Run `<path> --version` with a hard timeout and parse `citadel X.Y.Z`.
fn binary_version(path: &Path) -> Option<String> {
    let mut command = Command::new(path);
    command.arg("--version").stdin(Stdio::null());
    super::output_within(&mut command, VERSION_TIMEOUT)?
        .trim()
        .strip_prefix("citadel ")
        .map(|v| v.trim().to_string())
}

/// A resolved path for a row: without the `\\?\` prefix where Windows can do without it.
fn shown_path(path: &Path) -> std::path::Display<'_> {
    dunce::simplified(path).display()
}

/// The value clap accepts for `v` on the command line (e.g. `claude`, `global`).
fn cli_value(v: impl clap::ValueEnum) -> String {
    v.to_possible_value()
        .map(|p| p.get_name().to_string())
        .unwrap_or_default()
}

/// Turn the inspected state of one agent x scope location into report rows.
pub fn setup_checks(
    loc: &SetupLocation,
    skill: &SkillState,
    mcp: &std::result::Result<Option<McpEntry>, String>,
    stdio: Option<&StdioResolution>,
    http: Option<&ServeProbe>,
    current: &str,
) -> Vec<Check> {
    let agent = loc.agent.display_name();
    let scope = cli_value(loc.scope);
    let prefix = format!("{agent}  {scope}");
    let mut rows = Vec::new();

    if matches!(skill, SkillState::Missing) && matches!(mcp, Ok(None)) {
        return vec![Check::info(
            Section::Setup,
            "setup",
            format!("{agent} {scope} not configured"),
        )];
    }

    let skill_hint = format!(
        "citadel setup --agent {} --scope {scope} --only skill --force",
        cli_value(loc.agent)
    );
    match skill {
        SkillState::Missing => rows.push(Check::info(
            Section::Setup,
            "skill",
            format!("{prefix}  skill  not installed"),
        )),
        SkillState::Present {
            path,
            link_target,
            outdated,
        } => {
            let mut detail = format!("{prefix}  skill  {}", path.display());
            if let Some(target) = link_target {
                detail.push_str(&format!(" → {}", target.display()));
            }
            if *outdated {
                rows.push(
                    Check::warn(
                        Section::Setup,
                        "skill",
                        format!("{detail}  (outdated: differs from this binary's skill)"),
                    )
                    .with_hint(&skill_hint),
                );
            } else {
                rows.push(Check::ok(Section::Setup, "skill", detail));
            }
        }
        SkillState::Dangling { path, link_target } => rows.push(
            Check::fail(
                Section::Setup,
                "skill",
                format!(
                    "{prefix}  skill  {} → {} (target missing)",
                    path.display(),
                    link_target.display()
                ),
            )
            .with_hint(&skill_hint),
        ),
    }

    let mcp_path = loc.mcp_path.display();
    match mcp {
        Err(message) => rows.push(
            Check::fail(
                Section::Setup,
                "mcp",
                format!("{prefix}  MCP  {mcp_path}  (unreadable: {message})"),
            )
            .with_hint(&format!("fix or remove the citadel entry in {mcp_path}")),
        ),
        Ok(None) => rows.push(Check::info(
            Section::Setup,
            "mcp",
            format!("{prefix}  MCP  not configured ({mcp_path})"),
        )),
        Ok(Some(McpEntry::Stdio { command, args })) => {
            let shown = std::iter::once(command.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            let base = format!("{prefix}  MCP  {mcp_path}  (stdio: {shown}");
            rows.push(match stdio {
                Some(StdioResolution::NotFound) => Check::fail(
                    Section::Setup,
                    "mcp",
                    format!("{base} — command not found)"),
                )
                .with_hint("install citadel on PATH or re-run citadel setup"),
                Some(StdioResolution::Citadel {
                    path,
                    version: None,
                }) => Check::warn(
                    Section::Setup,
                    "mcp",
                    format!("{base} — could not read its version: {})", shown_path(path)),
                )
                .with_hint(&format!(
                    "run {} --version; if it fails, reinstall citadel ({})",
                    shown_path(path),
                    crate::update::upgrade_hint(current)
                )),
                Some(StdioResolution::Citadel {
                    path,
                    version: Some(found),
                }) if crate::update::check::normalize_version_str(found)
                    != crate::update::check::normalize_version_str(current) =>
                {
                    Check::warn(
                        Section::Setup,
                        "mcp",
                        format!(
                            "{base} — {} is {found}, doctor is {current})",
                            shown_path(path)
                        ),
                    )
                    .with_hint(&format!(
                        "update the citadel on PATH ({}) so the agent runs the same version",
                        crate::update::upgrade_hint(current)
                    ))
                }
                Some(StdioResolution::NotChecked { .. }) => Check::info(
                    Section::Setup,
                    "mcp",
                    format!("{base}) (version not checked)"),
                ),
                Some(StdioResolution::Relative) => Check::info(
                    Section::Setup,
                    "mcp",
                    format!("{base}) (relative command, not checked)"),
                ),
                Some(StdioResolution::SameAsDoctor | StdioResolution::Citadel { .. }) | None => {
                    Check::ok(Section::Setup, "mcp", format!("{base})"))
                }
            });
        }
        Ok(Some(McpEntry::Http { url })) => {
            let base = format!("{prefix}  MCP  {mcp_path}  (http: {url}");
            rows.push(match http {
                Some(ServeProbe::NotAnswering) => {
                    Check::warn(Section::Setup, "mcp", format!("{base} — not answering)"))
                        .with_hint(
                            "start it with `make run`, or re-run `citadel setup --transport stdio`",
                        )
                }
                _ => Check::ok(Section::Setup, "mcp", format!("{base})")),
            });
        }
    }
    rows
}

/// Say which directory the local scope was checked in.
pub fn local_scope_note(cwd: &Path) -> Check {
    Check::info(
        Section::Setup,
        "local scope",
        format!("local scope checked in {}", cwd.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::report::CheckStatus;
    use crate::skill::ROUTER_SKILL_MD;
    use crate::testing::link_dir;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn loc(agent: AgentKind, scope: SetupScope, dir: &Path) -> SetupLocation {
        setup_locations(dir, Some(dir))
            .into_iter()
            .find(|l| l.agent == agent && l.scope == scope)
            .expect("location")
    }

    fn present() -> SkillState {
        SkillState::Present {
            path: PathBuf::from("/s/citadel"),
            link_target: None,
            outdated: false,
        }
    }

    #[test]
    fn locations_cover_three_agents_two_scopes() {
        let dir = tempdir().unwrap();
        let locs = setup_locations(dir.path(), Some(dir.path()));
        assert_eq!(locs.len(), 6);
        let claude = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        assert!(claude.skill_path.ends_with(".claude/skills/citadel"));
        assert!(claude.mcp_path.ends_with(".claude.json"));
        assert!(!claude.mcp_is_toml);
        assert!(loc(AgentKind::Codex, SetupScope::Local, dir.path()).mcp_is_toml);
        let agy = loc(AgentKind::Agy, SetupScope::Local, dir.path());
        assert!(agy.mcp_path.ends_with("mcp_config.json"));
        assert_eq!(setup_locations(dir.path(), None).len(), 3);
    }

    #[test]
    fn skill_symlink_to_current_skill_is_present_not_outdated() {
        let dir = tempdir().unwrap();
        let canonical = dir.path().join("canon");
        std::fs::create_dir_all(&canonical).unwrap();
        std::fs::write(canonical.join("SKILL.md"), ROUTER_SKILL_MD).unwrap();
        let link = dir.path().join("link");
        link_dir(&canonical, &link);
        assert_eq!(
            inspect_skill(&link),
            SkillState::Present {
                path: link,
                link_target: Some(canonical),
                outdated: false
            }
        );
    }

    #[test]
    fn skill_with_old_content_is_outdated() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("SKILL.md");
        std::fs::write(&file, "old skill").unwrap();
        assert_eq!(
            inspect_skill(&file),
            SkillState::Present {
                path: file,
                link_target: None,
                outdated: true
            }
        );
    }

    #[test]
    fn missing_skill_is_missing() {
        let dir = tempdir().unwrap();
        assert_eq!(inspect_skill(&dir.path().join("nope")), SkillState::Missing);
    }

    #[test]
    fn dangling_symlink_is_dangling() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("link");
        let gone = dir.path().join("gone");
        link_dir(&gone, &link);
        assert_eq!(
            inspect_skill(&link),
            SkillState::Dangling {
                path: link,
                link_target: gone
            }
        );
    }

    #[test]
    fn mcp_entry_absent_in_valid_config_is_none() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        std::fs::write(&file, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        assert_eq!(read_mcp_entry(&file, false), Ok(None));
        std::fs::write(&file, "").unwrap();
        assert_eq!(read_mcp_entry(&file, false), Ok(None));
        assert_eq!(read_mcp_entry(&dir.path().join("absent"), false), Ok(None));
    }

    #[test]
    fn mcp_stdio_json_and_http_json_parse() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.json");
        std::fs::write(
            &file,
            r#"{"mcpServers":{"citadel":{"command":"citadel","args":["mcp"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_mcp_entry(&file, false),
            Ok(Some(McpEntry::Stdio {
                command: "citadel".into(),
                args: vec!["mcp".into()]
            }))
        );
        std::fs::write(
            &file,
            r#"{"mcpServers":{"citadel":{"type":"http","url":"http://127.0.0.1:4317/mcp"}}}"#,
        )
        .unwrap();
        assert_eq!(
            read_mcp_entry(&file, false),
            Ok(Some(McpEntry::Http {
                url: "http://127.0.0.1:4317/mcp".into()
            }))
        );
    }

    #[test]
    fn mcp_toml_parse() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[mcp_servers.other]\ncommand = \"x\"\n\n[mcp_servers.citadel]\ncommand = \"citadel\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();
        assert_eq!(
            read_mcp_entry(&file, true),
            Ok(Some(McpEntry::Stdio {
                command: "citadel".into(),
                args: vec!["mcp".into()]
            }))
        );
        std::fs::write(&file, "[mcp_servers.citadel]\nurl = \"http://h/mcp\"\n").unwrap();
        assert_eq!(
            read_mcp_entry(&file, true),
            Ok(Some(McpEntry::Http {
                url: "http://h/mcp".into()
            }))
        );
    }

    #[test]
    fn mcp_broken_json_is_err() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a.json");
        std::fs::write(&file, "{not json").unwrap();
        assert!(read_mcp_entry(&file, false).is_err());
        std::fs::write(&file, "= nope").unwrap();
        assert!(read_mcp_entry(&file, true).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stdio_command_symlinked_to_current_exe_is_same() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("real-citadel");
        std::fs::write(&exe, "x").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        symlink(&exe, bin.join("citadel")).unwrap();
        assert_eq!(
            resolve_stdio_command("citadel", Some(bin.as_os_str()), &exe),
            StdioResolution::SameAsDoctor
        );
    }

    #[test]
    fn stdio_command_missing_is_not_found() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::write(&exe, "x").unwrap();
        assert_eq!(
            resolve_stdio_command("citadel", Some(dir.path().as_os_str()), &exe),
            StdioResolution::NotFound
        );
        assert_eq!(
            resolve_stdio_command("citadel", None, &exe),
            StdioResolution::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn stdio_other_binary_reports_its_version() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::write(&exe, "x").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let fake = bin.join("citadel");
        exec_script(&fake, "echo 'citadel 9.9.9'");
        assert_eq!(
            resolve_stdio_command("citadel", Some(bin.as_os_str()), &exe),
            StdioResolution::Citadel {
                path: std::fs::canonicalize(&fake).unwrap(),
                version: Some("9.9.9".into())
            }
        );
    }

    #[cfg(unix)]
    fn exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_citadel_commands_are_never_run() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::write(&exe, "x").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = dir.path().join("ran");
        let body = format!("touch '{}'\necho 'citadel 9.9.9'", marker.display());
        for name in ["docker", "citadel-wrapper", "citadel"] {
            exec_script(&bin.join(name), &body);
        }
        let docker = std::fs::canonicalize(bin.join("docker")).unwrap();
        assert_eq!(
            resolve_stdio_command("docker", Some(bin.as_os_str()), &exe),
            StdioResolution::NotChecked {
                path: docker.clone()
            }
        );
        let wrapper = bin.join("citadel-wrapper");
        assert_eq!(
            resolve_stdio_command(wrapper.to_str().unwrap(), None, &exe),
            StdioResolution::NotChecked {
                path: std::fs::canonicalize(&wrapper).unwrap()
            }
        );
        for relative in ["./citadel", "bin/citadel", "../x"] {
            assert_eq!(
                resolve_stdio_command(relative, Some(bin.as_os_str()), &exe),
                StdioResolution::Relative
            );
        }
        // A relative PATH entry (such as `.`) is never searched.
        assert_eq!(
            resolve_stdio_command("citadel", Some(OsStr::new("bin")), &exe),
            StdioResolution::NotFound
        );
        assert!(!marker.exists(), "doctor ran a program it must not run");
    }

    #[cfg(unix)]
    #[test]
    fn citadel_with_unreadable_version_is_none() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::write(&exe, "x").unwrap();
        for (i, body) in ["exit 3", "echo 'something else'"].iter().enumerate() {
            let bin = dir.path().join(format!("bin{i}"));
            std::fs::create_dir(&bin).unwrap();
            exec_script(&bin.join("citadel"), body);
            let abs = bin.join("citadel");
            assert_eq!(
                resolve_stdio_command(abs.to_str().unwrap(), None, &exe),
                StdioResolution::Citadel {
                    path: std::fs::canonicalize(&abs).unwrap(),
                    version: None
                },
                "{body}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_resolved_path_is_shown_without_the_verbatim_prefix() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Local, dir.path());
        let entry = Ok(Some(McpEntry::Stdio {
            command: "citadel".into(),
            args: Vec::new(),
        }));
        for version in [None, Some("0.0.1".to_string())] {
            let stdio = StdioResolution::Citadel {
                path: PathBuf::from(r"\\?\C:\bin\citadel.exe"),
                version,
            };
            let rows = setup_checks(
                &l,
                &SkillState::Missing,
                &entry,
                Some(&stdio),
                None,
                "1.0.0",
            );
            let mcp = row(&rows, "mcp");
            let text = format!("{} {}", mcp.detail, mcp.hint.as_deref().unwrap());
            assert!(text.contains(r"C:\bin\citadel.exe"), "{text}");
            assert!(!text.contains(r"\\?\"), "{text}");
        }
    }

    #[test]
    fn unreadable_version_warns_not_mismatch_and_unchecked_is_info() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Local, dir.path());
        let entry = Ok(Some(McpEntry::Stdio {
            command: "citadel".into(),
            args: vec!["mcp".into()],
        }));
        let unreadable = StdioResolution::Citadel {
            path: PathBuf::from("/usr/bin/citadel"),
            version: None,
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &entry,
            Some(&unreadable),
            None,
            "1.0.0",
        );
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Warn);
        assert!(
            mcp.detail.contains("could not read its version"),
            "{}",
            mcp.detail
        );
        assert!(!mcp.detail.contains("doctor is"), "{}", mcp.detail);
        assert!(
            mcp.hint
                .as_deref()
                .unwrap()
                .contains("/usr/bin/citadel --version")
        );

        let unchecked = StdioResolution::NotChecked {
            path: PathBuf::from("/usr/bin/docker"),
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &entry,
            Some(&unchecked),
            None,
            "1.0.0",
        );
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Info);
        assert!(
            mcp.detail.ends_with("(version not checked)"),
            "{}",
            mcp.detail
        );
        assert!(mcp.hint.is_none());

        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &entry,
            Some(&StdioResolution::Relative),
            None,
            "1.0.0",
        );
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Info);
        assert!(mcp.detail.ends_with("(relative command, not checked)"));
        assert!(mcp.hint.is_none());
    }

    #[test]
    fn unconfigured_location_is_single_info_row() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Codex, SetupScope::Global, dir.path());
        let rows = setup_checks(&l, &SkillState::Missing, &Ok(None), None, None, "1.0.0");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, CheckStatus::Info);
        assert_eq!(rows[0].detail, "Codex global not configured");
    }

    #[test]
    fn broken_config_fails() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let rows = setup_checks(&l, &present(), &Err("bad json".into()), None, None, "1.0.0");
        let fail = rows
            .iter()
            .find(|c| c.status == CheckStatus::Fail)
            .expect("fail row");
        assert!(fail.detail.contains("bad json"));
        assert!(fail.hint.as_deref().unwrap().contains(".claude.json"));
    }

    fn row<'a>(rows: &'a [Check], name: &str) -> &'a Check {
        rows.iter().find(|c| c.name == name).expect("row")
    }

    #[test]
    fn missing_skill_with_mcp_configured_gets_an_info_row() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let entry = McpEntry::Stdio {
            command: "citadel".into(),
            args: vec!["mcp".into()],
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &Ok(Some(entry)),
            Some(&StdioResolution::SameAsDoctor),
            None,
            "1.0.0",
        );
        let skill = row(&rows, "skill");
        assert_eq!(skill.status, CheckStatus::Info);
        assert!(skill.detail.contains("skill  not installed"));
        assert!(skill.hint.is_none());
        assert_eq!(row(&rows, "mcp").status, CheckStatus::Ok);
    }

    #[test]
    fn missing_mcp_with_skill_present_gets_an_info_row() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let rows = setup_checks(&l, &present(), &Ok(None), None, None, "1.0.0");
        assert_eq!(row(&rows, "skill").status, CheckStatus::Ok);
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Info);
        assert!(mcp.detail.contains("MCP  not configured"));
        assert!(mcp.detail.contains(&l.mcp_path.display().to_string()));
        assert!(mcp.hint.is_none());
    }

    #[test]
    fn missing_command_fails() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let entry = McpEntry::Stdio {
            command: "citadel".into(),
            args: vec!["mcp".into()],
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &Ok(Some(entry)),
            Some(&StdioResolution::NotFound),
            None,
            "1.0.0",
        );
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Fail);
        assert!(mcp.detail.contains("stdio: citadel mcp"));
        assert_eq!(
            mcp.hint.as_deref(),
            Some("install citadel on PATH or re-run citadel setup")
        );
    }

    #[test]
    fn outdated_skill_warns() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let skill = SkillState::Present {
            path: l.skill_path.clone(),
            link_target: None,
            outdated: true,
        };
        let rows = setup_checks(&l, &skill, &Ok(None), None, None, "1.0.0");
        let skill = row(&rows, "skill");
        assert_eq!(skill.status, CheckStatus::Warn);
        let hint = skill.hint.as_deref().unwrap();
        assert!(hint.contains("--only skill") && hint.contains("--force"));
    }

    #[test]
    fn dangling_skill_fails_and_healthy_skill_is_ok_with_arrow() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Global, dir.path());
        let dangling = SkillState::Dangling {
            path: l.skill_path.clone(),
            link_target: PathBuf::from("/gone"),
        };
        let rows = setup_checks(&l, &dangling, &Ok(None), None, None, "1.0.0");
        assert_eq!(row(&rows, "skill").status, CheckStatus::Fail);
        assert!(row(&rows, "skill").hint.is_some());
        let linked = SkillState::Present {
            path: l.skill_path.clone(),
            link_target: Some(PathBuf::from("/canon")),
            outdated: false,
        };
        let rows = setup_checks(&l, &linked, &Ok(None), None, None, "1.0.0");
        assert_eq!(row(&rows, "skill").status, CheckStatus::Ok);
        assert!(row(&rows, "skill").detail.contains(" → /canon"));
    }

    #[test]
    fn other_binary_version_mismatch_warns_and_http_not_answering_warns() {
        let dir = tempdir().unwrap();
        let l = loc(AgentKind::Claude, SetupScope::Local, dir.path());
        let stdio = McpEntry::Stdio {
            command: "citadel".into(),
            args: vec!["mcp".into()],
        };
        let other = StdioResolution::Citadel {
            path: PathBuf::from("/usr/bin/citadel"),
            version: Some("0.1.0".into()),
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &Ok(Some(stdio.clone())),
            Some(&other),
            None,
            "1.0.0",
        );
        assert_eq!(row(&rows, "mcp").status, CheckStatus::Warn);
        assert!(row(&rows, "mcp").hint.is_some());
        let same = setup_checks(
            &l,
            &SkillState::Missing,
            &Ok(Some(stdio)),
            Some(&StdioResolution::SameAsDoctor),
            None,
            "1.0.0",
        );
        assert_eq!(row(&same, "mcp").status, CheckStatus::Ok);
        let http = McpEntry::Http {
            url: "http://127.0.0.1:4317/mcp".into(),
        };
        let rows = setup_checks(
            &l,
            &SkillState::Missing,
            &Ok(Some(http)),
            None,
            Some(&ServeProbe::NotAnswering),
            "1.0.0",
        );
        let mcp = row(&rows, "mcp");
        assert_eq!(mcp.status, CheckStatus::Warn);
        assert!(mcp.detail.contains("not answering"));
        assert!(mcp.hint.is_some());
    }

    #[test]
    fn hints_name_an_upgrade_that_works_on_this_platform() {
        let l = loc(AgentKind::Claude, SetupScope::Global, Path::new("/h"));
        let entry = Ok(Some(McpEntry::Stdio {
            command: "/usr/bin/citadel".to_string(),
            args: vec!["mcp".to_string()],
        }));
        for version in [None, Some("0.9.0".to_string())] {
            let stdio = StdioResolution::Citadel {
                path: PathBuf::from("/usr/bin/citadel"),
                version,
            };
            let rows = setup_checks(&l, &present(), &entry, Some(&stdio), None, "1.0.0");
            let hint = row(&rows, "mcp").hint.clone().expect("a hint");
            if cfg!(windows) {
                assert!(
                    hint.contains("Close the agents that use Citadel and stop any running citadel"),
                    "{hint}"
                );
                assert!(
                    hint.contains("cargo install") && hint.contains("--tag v1.0.0"),
                    "{hint}"
                );
                assert!(!hint.contains("citadel update"), "{hint}");
            } else if cfg!(not(target_env = "musl")) {
                assert!(hint.contains("(citadel update)"), "{hint}");
            }
        }
    }

    #[test]
    fn local_scope_note_names_the_directory() {
        let note = local_scope_note(Path::new("/work/proj"));
        assert_eq!(note.status, CheckStatus::Info);
        assert_eq!(note.detail, "local scope checked in /work/proj");
    }
}
