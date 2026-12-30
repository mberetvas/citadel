# Windows support, release 1 (0.12.2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Citadel 0.12.2 works correctly on Windows, and no change merges until its tests pass there.

**Architecture:** Windows gets its own branch in place, in the few functions that already split by system. Three small modules hold what several places share: `src/testing.rs` (test helpers), `src/programs.rs` (finding a program) and `src/windows.rs` (the Windows calls std lacks). First the tests compile on Windows, then each task turns a named group of failing tests green, and the CI jobs come near the end.

**Tech Stack:** Rust 1.100.1 (edition 2024), tokio 1, rusqlite. New direct dependencies: `dunce` 1 everywhere; `junction` 2, `same-file` 1 and `windows-sys` 0.61 on Windows only. GitHub Actions `windows-latest`.

**Spec:** `Docs/superpowers/specs/2026-12-30-windows-support-design.md`. Read "Constraints", "Measured facts" and 1.1 to 1.11 before any task. This plan's tasks are the atomic tasks for this work. Releases 2 and 3 get their own plans.

## Global Constraints

- Branch `feat/windows-support`, one pull request for the whole release. Red test first, one Conventional Commit per task, never a commit on `main`.
- Gate before every commit, on Windows, from a normal (non-administrator) PowerShell without Git's Unix tools on `PATH`:
  `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, the same with `--no-default-features`, `cargo test --locked`. Until Task 11, the only tests that may fail are those a later task lists under "Turns green"; add `--no-fail-fast`, or cargo stops after the first test program with a failure.
- To run some tests: `cargo test --locked --lib -- <part of a name> <another>`. Cargo accepts more than one only after `--`.
- macOS and Linux keep their behaviour. Only two texts change there: the process row of `doctor` and what `update` says without a download (Task 7).
- No step needs administrator rights, and no test may depend on the rights of the account. GitHub's runners are administrators, so symbolic links succeed there: test the fallback by forcing the failure.
- GitHub's `%TEMP%` holds a short name (`C:\Users\RUNNER~1\…`). Compare canonical paths, never a `tempdir()` path with one Citadel resolved.
- `unsafe` only in `src/windows.rs`, plus one call in `tests/shutdown.rs` (only a test has to send Ctrl-Break). `unwrap`/`expect` only in tests.
- `junction` is the only new crate in `Cargo.lock`; the other three are already there.
- Sources change only through `SourceLifecycle`. Run `cargo test --locked sources` after every change in `src/sources/`, `src/mcp/` or `src/ingest/`.
- Leave the `citadel mcp` processes that run on the owner's PC alone, and do not reinstall the program they run from.

## Review Focus

What the spec implies but does not name. Each has a test in the task that owns the code.

1. **Patterns typed the Windows way.** PowerShell completes `--exclude .\docs\`, and people write `--include guides\*.md`. Both must work like `/`; today they silently match nothing. (Tasks 8 and 9)
2. **A folder more than 260 characters deep** below a Source with a high safety level. Windows keeps `\\?\` on such a path, so comparing the two paths as written would let an agent add it with weaker safety. (Task 8)
3. **A home folder with a space and an accent** (`C:\Users\Zoë Müller`): skill links and the process list must work. (Tasks 2 and 7)
4. **A PowerShell that hangs or is blocked by company policy.** `doctor` must finish and say that it could not list the processes. (Task 7)
5. **`"command": "C:citadel.exe"` in a project's `.mcp.json`.** That is a relative path: it means the current folder of drive C. `doctor` must not run it. (Task 3)

---

### Task 1: The tests compile on Windows

**Files:**
- Create: `.gitattributes`, `src/testing.rs`
- Modify: `src/lib.rs`, `src/daemon/service.rs:142,150`
- Test: `src/cli/mod.rs:3186`, `src/ui/mod.rs:1986`, `src/mcp/mod.rs:1400,1424`, `src/ingest/browser.rs:310,446`, `src/sources/tests.rs:1303-1323`, `src/sources/claim_tests.rs:111`, `src/daemon/mod.rs:620,938,988`, `tests/windows_setup.rs:29-31`

**Interfaces:**
- Produces, in `src/testing.rs` (`#[cfg(test)] pub(crate) mod testing;` in `src/lib.rs`):
  ```rust
  /// Another process of this user, running until `end` or the drop.
  pub(crate) struct LiveProcess(std::process::Child);
  impl LiveProcess {
      pub(crate) fn start() -> Self;    // `sort` with a piped stdin: every system has it, and it waits for its input
      pub(crate) fn pid(&self) -> i64;
      pub(crate) fn end(&mut self);     // kill and wait; the handle stays open, so Windows cannot give the pid away
  }
  ```

**Turns green:** `cli::tests::the_readme_sample_is_the_real_output`, `sources::tests::database_open_failure_after_the_driver_keeps_its_error_and_closes_the_run`.

- [ ] **Step 1: Check files out with LF.** Start only when `git status --short` prints nothing: the last command throws away uncommitted changes. Create `.gitattributes` with the single line `* text=auto eol=lf`, then run `git rm -rq --cached .` and `git reset -q --hard` once, which rewrites the files and keeps the new one. Check: `git ls-files --eol | Select-String 'w/crlf'` prints nothing.

- [ ] **Step 2: See the tests fail.** Run `cargo test --locked --no-run`. Expected: 10 errors, among them `could not find unix in os` in `src/cli/mod.rs` and `missing fields exists and would_overwrite_citadel` in `tests/windows_setup.rs`.

- [ ] **Step 3: Write the helper and its test** `a_live_process_runs_until_it_is_ended`: `try_wait()` finds it running after 200 ms, and ended after `end()`.

- [ ] **Step 4: Use it.** The three `std::os::unix::process::parent_id()` calls become `other.pid()`. Bind `let other = LiveProcess::start();` early enough to live to the end of the test: written inside the statement it is dead before Citadel looks. `manage_update_reports_already_syncing` loses its `#[cfg(unix)]`. `dead_pid()` in `src/daemon/mod.rs` and `Command::new("true")` in `claim_tests.rs` become a `LiveProcess` on which `end()` was called and which the test keeps.

- [ ] **Step 5: Repair the rest.**
  - `fake_executable` in `src/ingest/browser.rs`: `chmod` on Unix only.
  - `failing_first_finish_open`: keep `chmod` on Unix. On Windows open `vault.db` at `Stage::Finishing` with `OpenOptions::new().read(true).share_mode(0)` and drop that handle at `Stage::Recording`; while it is open, every other open fails. `restore_db_permissions` does nothing there.
  - `tests/windows_setup.rs`: `exists: false, would_overwrite_citadel: false` in the action, `transport: McpTransport::Stdio` in the plan. Change nothing else in it.
  - `file_data_dir` and `inspect_file` in `src/daemon/service.rs`: `#[cfg_attr(not(unix), allow(dead_code))]`. Gate the imports that only Unix tests use, such as `SafetyLevel` (`src/daemon/mod.rs:620`) and `OsString` (`tests/doctor.rs`).

- [ ] **Step 6: Run the gate.** Expected: everything compiles, clippy is clean, and only tests that Tasks 2 to 11 list still fail.

- [ ] **Step 7: Commit** `test: compile the tests on Windows and check files out with LF`

---

### Task 2: Skill links without symlink rights

**Files:**
- Modify: `Cargo.toml`, `src/fsutil.rs` (`remove_existing_path`, `create_dir_symlink`), `src/skill/mod.rs:103`, `src/testing.rs`
- Test: `src/fsutil.rs`, `src/skill/mod.rs:175-204`, `src/setup/mod.rs:489`, `src/daemon/supervision.rs:850`, `tests/windows_setup.rs`

**Interfaces:**
- `pub(crate) fn create_dir_symlink(target: &Path, link: &Path) -> Result<()>` keeps its signature.
- Produces: `pub(crate) fn link_dir(target: &Path, link: &Path)` in `src/testing.rs`: a symlink on Unix, a junction on Windows, `expect` on failure.
- `Cargo.toml`: `[target.'cfg(windows)'.dependencies]` with `junction = { version = "2", default-features = false }`.

**Turns green:** `setup::tests::apply_plan_scaffolds_agy_local_plugin_and_claude_global_symlink`; `skill::tests::{global_install_writes_canonical_and_symlinks_claude, refuses_overwrite_without_force_and_overwrites_with_force, rejects_path_combined_with_global_and_supports_all_targets}`; in `tests/windows_setup.rs` `setup_links_the_skill_and_force_replaces_the_link` and `global_skill_install_links_and_reinstalls_with_force`.

- [ ] **Step 1: Write the failing tests** in `src/fsutil.rs`:

```rust
/// An administrator may make symbolic links, so the refusal is forced.
#[cfg(windows)]
#[test]
fn a_refused_symlink_becomes_a_junction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (target, link) = (dir.path().join("skill"), dir.path().join("link"));
    std::fs::create_dir(&target).expect("mkdir");
    std::fs::write(target.join("SKILL.md"), "x").expect("write");
    let refused = |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(1314));

    // On a disk that cannot hold a junction, `junction::create` leaves an empty folder.
    let half_made = |_: &Path, link: &Path| {
        std::fs::create_dir(link)?;
        Err(std::io::Error::other("no junctions here"))
    };
    let err = link_folder_by(&target, &link, refused, half_made).expect_err("both failed");
    assert!(err.to_string().contains("Developer Mode"), "{err}");
    assert!(!link.exists(), "nothing is left in the link's place");

    link_folder_by(&target, &link, refused, |t, l| junction::create(t, l)).expect("junction");
    assert!(junction::exists(&link).expect("junction"));
    assert_eq!(std::fs::read_to_string(link.join("SKILL.md")).expect("read"), "x");

    let taken = |_: &Path, _: &Path| Err(std::io::ErrorKind::AlreadyExists.into());
    let never = |_: &Path, _: &Path| panic!("only a missing right leads to a junction");
    link_folder_by(&target, &link, taken, never).expect_err("another error is passed on");
}
```

  And, on every system, `removing_a_folder_link_keeps_what_it_leads_to`: `remove_existing_path` on a `testing::link_dir` removes the link and leaves the folder's file alone. It also removes a link whose folder is gone.

- [ ] **Step 2: Let the module's other tests run on Windows.** It becomes `#[cfg(test)]`. Only `new_file_gets_the_same_mode_as_fs_write`, `existing_file_keeps_its_mode` and `dangling_symlink_is_written_through_and_survives` stay `#[cfg(unix)]`. The dangling link of `a_staged_file_is_created_only_where_nothing_is` is a `link_dir` to a folder that is then removed. `a_failed_rename_removes_the_temp_file` expects the error of `StagedFile::new(&folder, "a").and_then(StagedFile::replace)`: Windows already refuses to give a file the attributes of a folder.

- [ ] **Step 3: Run** `cargo test --locked --lib -- fsutil`. Expected: does not compile (`link_folder_by`, `link_dir` missing).

- [ ] **Step 4: Implement** in `src/fsutil.rs`:
  - `#[cfg(windows)] fn link_folder_by(target, link, symlink: impl FnOnce(&Path, &Path) -> io::Result<()>, junction: impl FnOnce(&Path, &Path) -> io::Result<()>) -> Result<()>`: the junction only on `raw_os_error() == Some(1314)`. When it fails too, remove the empty folder it left (not on `AlreadyExists`: that one is not ours) and return `VaultError::Config("cannot link {link} to {target}: this account may not create symbolic links, and a junction failed too: {err}. Turn on Developer Mode in Windows Settings and run the command again")`. The Windows `create_dir_symlink` calls it with `symlink_dir` and `junction::create`.
  - `remove_existing_path`: on Windows a link whose `FileTypeExt::is_symlink_dir()` is true (junctions too) goes through `std::fs::remove_dir`.
  - `src/skill/mod.rs:103` calls `remove_existing_path(&canonical_dir)` instead of `remove_file`.

- [ ] **Step 5: Move the other link tests over.** `create_test_symlink` in `src/skill/mod.rs`, the shared-folder tests at `src/skill/mod.rs:204` and `src/setup/mod.rs:489`, and the block at `src/daemon/supervision.rs:850` use `link_dir` and lose their `#[cfg(unix)]`. In `tests/windows_setup.rs` the home of `setup_links_the_skill_and_force_replaces_the_link` becomes the folder `Zoë Müller` inside the `tempdir()`.

- [ ] **Step 6: Run** `cargo test --locked --lib -- fsutil skill setup` and `cargo test --locked --test windows_setup`. Expected: all pass except `doctor_finds_commands_named_without_their_extension` (Task 3). Then the gate.

- [ ] **Step 7: Commit** `fix(setup): link skills with a junction where Windows refuses symlinks`

---

### Task 3: Find programs by their Windows names

**Files:**
- Create: `src/programs.rs` (`pub(crate) mod programs;` in `src/lib.rs`)
- Modify: `Cargo.toml` (`dunce = "1"` under `[dependencies]`), `src/doctor/setup.rs:210-260`, `src/ingest/browser.rs:236-245`
- Test: `src/programs.rs`, `src/doctor/setup.rs:468`, `src/ingest/browser.rs:443-470`, `tests/windows_setup.rs`

**Interfaces:**
- Produces, in `src/programs.rs`:
  ```rust
  /// The files this system tries to start for `path`, in order. On Windows a name that ends in none of
  /// `PATHEXT`'s extensions gets each of them and is no program without one; elsewhere it is `path` itself.
  pub(crate) fn candidates(path: &Path) -> Vec<PathBuf>;
  #[cfg(any(windows, test))]
  fn with_extensions(path: &Path, pathext: Option<&OsStr>) -> Vec<PathBuf>;  // `.COM;.EXE;.BAT;.CMD` when unset or empty
  ```
- `resolve_stdio_command(command, path_env, current_exe) -> StdioResolution` keeps its signature.

**Turns green:** `doctor_finds_commands_named_without_their_extension`, `ingest::browser::tests::ignores_non_executable_files_and_missing_path`.

- [ ] **Step 1: Write the failing tests.** In `src/programs.rs`:

```rust
#[test]
fn a_name_without_an_extension_gets_each_of_pathext() {
    let tried = |name: &str, pathext: Option<&str>| -> Vec<String> {
        with_extensions(Path::new(name), pathext.map(OsStr::new))
            .iter()
            .map(|path| path.display().to_string())
            .collect()
    };
    assert_eq!(tried("citadel", None), ["citadel.com", "citadel.exe", "citadel.bat", "citadel.cmd"]);
    assert_eq!(tried("citadel", Some("")), tried("citadel", None));
    assert_eq!(tried("citadel", Some(".EXE;;.PS1")), ["citadel.exe", "citadel.ps1"]);
    assert_eq!(tried("Citadel.EXE", None), ["Citadel.EXE"]);
    // What follows the last dot is an extension only when PATHEXT has it.
    assert_eq!(tried("chrome-120.0", Some(".EXE")), ["chrome-120.0.exe"]);
}
```

  In `tests/windows_setup.rs`:

  | Test | What it does | Asserts |
  |---|---|---|
  | `doctor_never_resolves_a_drive_relative_command` | resolves `C:citadel.exe`, `C:citadel`, `\citadel.exe` and `.\citadel.exe` with the real `PATH` | each is `Relative`, so no project's config can make `doctor` run a program from the current folder |
  | `doctor_reads_the_version_of_another_citadel_exe` | copies `CARGO_BIN_EXE_citadel` to `citadel.exe` in a scratch folder and runs it once with `--version` (Windows scans a new program at its first start, which can outlast `doctor`'s two seconds); then resolves `citadel` with that folder as `PATH` | `Citadel` with this version |

  In `src/ingest/browser.rs`, `fake_executable` writes `<name>.exe` on Windows. `ignores_non_executable_files_and_missing_path` keeps its body: a bare `google-chrome` is no program there either.

- [ ] **Step 2: Run** `cargo test --locked --lib -- programs browser` and `cargo test --locked --test windows_setup`. Expected: the first does not compile; the second fails on its three `doctor_` tests.

- [ ] **Step 3: Implement.** Extensions are appended in lower case, so the paths `doctor` shows look normal.
  - `resolve_stdio_command`: a command with a path prefix that is not absolute is `Relative`. An absolute command takes the first of `candidates(..)` that exists; a bare name the first that `is_file()` in the absolute folders of `path_env`. "Is it Citadel" looks at the name of the file found, before links are resolved: `citadel` on Unix, `citadel.exe` in any letter case on Windows. Everything else is `NotChecked`, `.cmd` and `.bat` included, and is never run.
  - `find_browser_on_path` tries `candidates(&dir.join(name))` with `is_executable`.
  - The rows that show a resolved path print `dunce::simplified(path)`.

- [ ] **Step 4: Run doctor's setup tests on Windows too.** `src/doctor/setup.rs:468` becomes `#[cfg(test)]`, and its links to folders use `testing::link_dir`. Only the tests that need a link to a file or a shell script stay `#[cfg(unix)]`: `stdio_command_symlinked_to_current_exe_is_same`, `stdio_other_binary_reports_its_version`, `non_citadel_commands_are_never_run`, `citadel_with_unreadable_version_is_none`.

- [ ] **Step 5: Run** Step 2's commands, `cargo test --locked --lib -- doctor`, then the gate. Expected: pass.

- [ ] **Step 6: Commit** `fix(doctor): find commands by their Windows names`

---

### Task 4: One home folder

**Files:**
- Modify: `src/config.rs`, `src/cli/mod.rs:975,1094`, `src/skill/mod.rs:39`
- Test: `tests/doctor.rs`, `tests/windows_setup.rs`

**Interfaces:**
- Produces: `pub(crate) fn home_dir() -> Option<PathBuf>` in `src/config.rs`: `std::env::home_dir()` on Windows, today's `directories::BaseDirs` answer elsewhere. (Not std on Unix: for an empty `HOME` std answers `""`, `directories` the account's home.)

**Turns green:** `doctor_with_home_as_cwd_skips_local_scope`, `doctor_on_fresh_home_creates_nothing`.

- [ ] **Step 1: Write the failing test** in `tests/doctor.rs`, and let `doctor_with` set `USERPROFILE` to `env.home` beside `HOME`. `doctor` only reads, so nothing happens to the real home folder it still finds.

  `the_home_folder_is_userprofile_whatever_home_says`, `#[cfg(windows)]`: with an old `SKILL.md` in `.agents/skills/citadel` below `env.home` (`doctor` names a folder only where something is set up) and `HOME` set to another folder, the detail of some row contains `env.home`. Git Bash sets `HOME` and PowerShell does not; both must mean the same home folder.

- [ ] **Step 2: Run** `cargo test --locked --test doctor`. Expected: the new test and the two listed ones fail.

- [ ] **Step 3: Implement `home_dir`** and call it at the three places. `src/daemon/service.rs` keeps `BaseDirs`.

- [ ] **Step 4: Only now add the test for installing,** in `tests/windows_setup.rs`. Before Step 3 it would write into your own home folder.

  `a_global_install_goes_to_userprofile`: `citadel skill install --global --target claude`, with `USERPROFILE` and `HOME` set to two empty scratch folders, writes `.agents/skills/citadel/SKILL.md` below the first and nothing below the second. It also sets `CITADEL_HOME`: without `AppData\Roaming` and `AppData\Local` in the profile there is no data folder, and Citadel stops.

- [ ] **Step 5: Run** `cargo test --locked --test doctor --test windows_setup`, then the gate. Expected: pass.

- [ ] **Step 6: Commit** `fix(setup): use USERPROFILE as the home folder on Windows`

---

### Task 5: A daemon lock that leaves the pid readable

**Files:**
- Modify: `src/daemon/mod.rs:48-155`
- Test: `src/daemon/mod.rs`, `src/daemon/supervision.rs:485-590`

**Interfaces:**
- `PidLock::acquire(path: &Path) -> Result<Self>` and `daemon_status(&VaultConfig) -> Result<DaemonStatus>` keep their signatures.
- Produces: `pub(crate) fn acquire_as(path: &Path, pid: u32) -> Result<Self>` on `PidLock`, which `acquire` calls with its own pid and the fake daemons with theirs.

**Turns green:** the 16 failing `daemon::supervision::tests`, `daemon::info::tests::pid_file_format_is_unchanged`, `daemon::tests::pid_lock_prevents_second_instance`, `doctor::version::tests::daemon_info_with_other_pid_is_ignored`.

- [ ] **Step 1: Write the failing tests** in `src/daemon/mod.rs`:

  | Test | What it does | Asserts |
  |---|---|---|
  | `looking_at_the_status_creates_nothing` | `daemon_status` on an empty vault folder | `Stopped`; the folder is still empty |
  | `a_daemon_of_an_older_version_still_counts` (Windows) | up to 0.12.1 the daemon locked `daemon.pid` itself, so nobody could read it: write `4321` into it and hold a `File::try_lock` on it | `Running(0)`; with a `daemon.json` for pid 4321, `Running(4321)`; `PidLock::acquire` fails with `AlreadyRunning`, and succeeds once that lock is gone |
  | `the_lock_file_stays_when_the_pid_file_goes` (Windows) | take a `PidLock` and drop it | `daemon.pid` is gone, `daemon.lock` is there, the status is `Stopped` |

- [ ] **Step 2: Run** `cargo test --locked --lib -- daemon`. Expected: the two Windows tests fail along with the listed ones.

- [ ] **Step 3: Implement.** Unix keeps its code, with `pid` as a parameter. On Windows:
  - The lock is on `path.with_extension("lock")`, created when missing and never deleted. `daemon.pid` is written after the lock is held and, on drop, removed before the lock is released.
  - `fn is_locked(path: &Path) -> io::Result<bool>` reads one byte: os error 33 means locked, a missing file means free. Status only reads, so it never gets in the way of a daemon that starts at that moment, and creates nothing.
  - `acquire_as` holding `daemon.lock` still answers `AlreadyRunning` when `daemon.pid` is locked. `daemon_status`: lock file locked → the pid from `daemon.pid`, else 0; `daemon.pid` locked → the pid from `daemon.json`, else 0; neither → `Stale` when `daemon.pid` exists, else `Stopped`.

- [ ] **Step 4: Let the fakes use it.** `World::launch` takes its lock with `PidLock::acquire_as(&self.pid_path, pid)`, `FakeDaemon` holds the `PidLock`, and `World::exit` only drops the daemon. `stop_waits_for_a_daemon_to_write_its_pid` gets a `stop_timeout` of 5 s of its own: with the 300 ms of the others it leaves a busy computer 150 ms, and it failed once in a loaded run on Windows.

- [ ] **Step 5: Run** `cargo test --locked --lib -- daemon doctor`, then the gate. Expected: pass.

- [ ] **Step 6: Commit** `fix(daemon): keep the pid readable while the daemon runs on Windows`

---

### Task 6: An interrupted Sync frees its Source

**Files:**
- Create: `src/windows.rs` (`#[cfg(windows)] mod windows;` in `src/lib.rs`)
- Modify: `Cargo.toml`, `src/sources/claim.rs:30-125,160-170`
- Test: `src/windows.rs`, `src/sources/claim_tests.rs:12-24,105-118`

**Interfaces:**
- `Cargo.toml`: `windows-sys = { version = "0.61", features = ["Win32_Foundation", "Win32_System_Threading"] }` for Windows.
- Produces, in `src/windows.rs`:
  ```rust
  //! The Windows calls std has no function for: the crate's only `unsafe` code.
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub(crate) enum Process {
      /// No such process, or it has ended.
      Gone,
      /// `started_at` in Unix seconds.
      Running { started_at: i64 },
      /// Windows will not say, as for another account's process.
      Unknown,
  }
  pub(crate) fn process(pid: u32) -> Process;
  ```
- `ClaimEnv::pid_alive` becomes `Arc<dyn Fn(i64, i64) -> bool + Send + Sync>`: whether the process that claimed at the second value (Unix seconds) under this pid still runs. Unix ignores the second value.

**Turns green:** `sources::claim::tests::real_liveness_check_sees_dead_and_live_pids`, `daemon::tests::scheduler_picks_source_with_dead_claim`.

- [ ] **Step 1: Write the failing tests.** In `claim_tests.rs`, `real_liveness_check_sees_dead_and_live_pids` passes `(env.now)()` as the time of the claim: this process and a `LiveProcess` run; after `end()` the latter does not. New:

```rust
/// Windows soon gives an old pid to a new process: it cannot have taken a claim before it started.
#[cfg(windows)]
#[test]
fn a_process_that_started_after_the_claim_does_not_hold_it() {
    use crate::windows::Process;
    let started = |started_at| holds_claim(Process::Running { started_at }, T0);
    assert!(started(T0 - 5) && started(T0 + 120), "two minutes for a corrected clock");
    assert!(!started(T0 + 121));
    assert!(!holds_claim(Process::Gone, T0));
    assert!(holds_claim(Process::Unknown, T0), "the 6-hour limit ends it");
}
```

  In `src/windows.rs`: `process(std::process::id())` is `Running` with `started_at` in the last day; `process(u32::MAX - 3)` is `Gone`; a `LiveProcess` is `Running`, and `Gone` after `end()`.

- [ ] **Step 2: Run** `cargo test --locked --lib -- claim windows`. Expected: does not compile.

- [ ] **Step 3: Implement `process`.** `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid)`: no handle and `ERROR_INVALID_PARAMETER` is `Gone`, any other error `Unknown`. `WaitForSingleObject(handle, 0) != WAIT_TIMEOUT` is `Gone`: the exit code cannot tell, because a program may end with 259. `GetProcessTimes` gives the start; when it fails, `Unknown`. Close the handle on every path. A `FILETIME` counts 100 ns ticks from 1601: `ticks / 10_000_000 - 11_644_473_600`.

- [ ] **Step 4: Implement the claim rule** in `claim.rs`: `#[cfg(windows)] fn holds_claim(process: Process, claimed_at: i64) -> bool` with `const CLOCK_SLACK_SECS: i64 = 120;`, and a pid outside `u32` is not running. `try_acquire` passes the `claimed_at` it already reads. Add the start time to the module comment's list of reasons for a takeover.

- [ ] **Step 5: Run** Step 2's command and `cargo test --locked sources`, then the gate. Expected: pass.

- [ ] **Step 6: Commit** `fix(sources): free a Source at once when its Sync was killed on Windows`

---

### Task 7: `doctor` and `update` say what they know

**Files:**
- Modify: `src/doctor/running.rs:40-50,160-225`, `src/doctor/mod.rs:158`, `src/doctor/setup.rs:263-300`, `src/doctor/version.rs:75`, `src/daemon/supervision.rs:461`, `src/update/mod.rs:41-64,216-255`
- Test: the same files, `tests/doctor.rs`

**Interfaces:**
- Produces:
  ```rust
  // src/doctor/running.rs
  pub fn gather_processes() -> Option<Vec<CitadelProcess>>;            // `None`: the system gave no list
  pub fn process_check(procs: Option<&[CitadelProcess]>) -> Check;
  #[cfg(any(windows, test))]
  fn parse_process_json(text: &str) -> Option<Vec<CitadelProcess>>;
  // src/doctor/mod.rs, taken out of `binary_version`; stdin is the caller's to set
  /// What `command` printed when it succeeded within `limit`. It is ended when it did not.
  fn output_within(command: &mut Command, limit: Duration) -> Option<String>;
  // src/update/mod.rs
  pub fn target_triple() -> Option<&'static str>;
  /// The command that installs v`latest` here: `citadel update` where a release can be downloaded, else cargo's.
  pub(crate) fn upgrade_command(latest: &str) -> String;
  fn upgrade_command_for(triple: Option<&str>, latest: &str) -> String;
  ```

**Turns green:** `update::tests::end_to_end_update_against_mock_release_server` (not run on Windows until release 2, see Step 5).

- [ ] **Step 1: Write the failing tests for the process row.** In `src/doctor/running.rs`:

  `a_missing_process_list_is_not_zero_processes`: `process_check(None)` is an `Info` row that says `could not list citadel processes`. And:

```rust
#[test]
fn the_windows_list_finds_daemon_and_serve_only() {
    let json = r#"[{"ProcessId":7,"CommandLine":"\"C:\\Users\\Zoë Müller\\citadel.exe\" daemon start --foreground"},
        {"ProcessId":8,"CommandLine":"citadel serve"},{"ProcessId":9,"CommandLine":"citadel mcp"},
        {"ProcessId":10,"CommandLine":null}]"#;
    let found: Vec<_> = parse_process_json(&format!("\u{feff}{json}"))
        .expect("json")
        .iter()
        .map(|process| (process.pid, process.kind))
        .collect();
    assert_eq!(found, [(7, ProcessKind::Daemon), (8, ProcessKind::Serve)]);
    assert_eq!(parse_process_json("[]"), Some(Vec::new()));
    assert_eq!(parse_process_json("Access denied"), None);
}
```

  In `src/doctor/mod.rs`, which gets its first tests module, `output_is_awaited_up_to_the_limit`: this test program with `--list "no such test"` gives a text with `0 tests`; `sort` with a piped stdin, which waits for its input, gives `None` after a limit of 200 ms; so does a program that does not exist.

- [ ] **Step 2: Write the end-to-end tests** in `tests/doctor.rs`:
  - `doctor_sees_a_server_that_runs`: start `citadel serve --bind 127.0.0.1:0` with a vault of its own, in a guard that kills it (as `Server` in `tests/shutdown.rs`). In one of three runs of `doctor --json` the `processes` row must neither start with `could not` nor contain `, 0 serve`. Only a real run shows that the command for the list works.
  - `env()` creates `home\AppData\Roaming` on Windows: every profile has it, and the PowerShell that lists the processes creates it where it is missing. `doctor_on_fresh_home_creates_nothing` compares everything below `home` before and after.

- [ ] **Step 3: Implement `doctor`'s part.**
  - `gather_processes` on Unix: `ps` that cannot start or fails is `None`. On Windows `output_within`, limit 10 s, of `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` by full path with `-NoProfile`, `-NonInteractive`, `-Command` and
    `[Console]::OutputEncoding=[Text.Encoding]::UTF8; ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_Process -Filter 'Name=''citadel.exe''' | Select-Object ProcessId,CommandLine)`.
  - Both parsers share the rule that turns arguments into a `ProcessKind`. The program itself may be quoted; a process without a command line belongs to another account and is left out.
  - `ServiceState::Unsupported` reads `background service not supported on Windows yet` on Windows, `not supported on this platform` elsewhere; `service_unsupported_is_one_info_row` expects each on its system.
  - `terminate` off Unix: `stopping the daemon (pid {pid}) is not supported on Windows yet; end it with: taskkill /PID {pid} /F`, with a Windows test. The restart after an update already prints that reason.

- [ ] **Step 4: Write the failing tests for `update`** in `src/update/mod.rs`. `spawn_mock_release_server` names its archive after `target_triple().unwrap_or("no-download")`; `musl_builds_have_no_release_tarball` expects `None`.

```rust
#[test]
fn a_platform_without_a_download_gets_the_cargo_command() {
    assert_eq!(upgrade_command_for(Some("aarch64-apple-darwin"), "0.12.2"), "citadel update");
    assert_eq!(
        upgrade_command_for(None, "0.12.2"),
        "cargo install --git https://github.com/mberetvas/citadel --tag v0.12.2 --locked --force"
    );
}
```

  `without_a_download_update_says_so_before_it_asks`, `#[cfg(windows)]` until release 2: `run_update` from 0.1.0 against the mock server, with `yes: false` and `stdin_is_tty: Some(true)`. The error ends with `--tag v0.2.0 --locked --force` and contains `Close the agents`, and nothing was printed.

  `cli_behind_is_warn_with_update_hint` expects `upgrade_command("0.4.0")`.

- [ ] **Step 5: Implement.** `release_target_triple` returns an `Option`. `run_update` fails right after the `check_only` answer, before the lite-build warning and the question, with `VaultError::Validation`: `no citadel download exists for {os}/{arch}` (`{arch} (musl)` for a musl build), then `; to upgrade, run: {upgrade_command}`, or on Windows `. Close the agents that use Citadel first (cargo cannot replace a running program), then run: {upgrade_command}`. `end_to_end_update_against_mock_release_server` becomes `#[cfg(not(windows))]`, with "no Windows download before 0.13.0" as the reason. Other texts that say `citadel update` stay: on Windows it now answers with the command that works.

- [ ] **Step 6: Run** `cargo test --locked --lib -- doctor update supervision`, `cargo test --locked --test doctor`, then the gate. Look at the result once: `.\target\debug\citadel.exe doctor` shows `0 daemon processes, 0 serve processes` and `background service not supported on Windows yet`.

- [ ] **Step 7: Commit** `fix(doctor,update): name what works on Windows and what could not be checked`

---

### Task 8: Folder Sources are stored as `C:\…`

**Files:**
- Modify: `src/sources/origin.rs:175-196`, `src/sources/mod.rs:582-596`, `src/sources/posture.rs:201-222`, `src/ingest/local.rs:20-38`
- Test: `src/sources/origin.rs`, `src/sources/tests.rs`, `src/ingest/local.rs`

**Interfaces:**
- Produces, in `src/sources/origin.rs`:
  ```rust
  /// A folder Origin in the one spelling to compare by. Up to 0.12.1 Windows Origins were stored as
  /// `\\?\C:\docs`, and a path too long for the short form still is.
  pub(crate) fn comparable_folder(origin: &str) -> &Path;   // drops `\\?\` unless `UNC\` follows; the same on every system
  ```
- `canonicalize_local_dir` keeps returning the `\\?\` path: the walk and the watcher need it for long paths.

**Turns green:** nothing; these are new tests. It also closes a gap the first version of the spec did not name: `check_local_floor` compares the stored paths as written, and `\\?\C:\docs` is not a parent of `C:\docs\sub`. Once new Origins are shorter, an agent could add a subfolder of an older Source with weaker safety.

- [ ] **Step 1: Write the failing tests.** In `src/sources/origin.rs`:

```rust
#[test]
fn a_folder_origin_compares_without_the_long_path_prefix() {
    for (stored, plain) in [
        (r"\\?\C:\docs", r"C:\docs"),
        (r"C:\docs", r"C:\docs"),
        (r"\\?\UNC\server\share\docs", r"\\?\UNC\server\share\docs"),
        ("/home/me/docs", "/home/me/docs"),
    ] {
        assert_eq!(comparable_folder(stored), Path::new(plain));
    }
}
```

  In `src/sources/tests.rs`, `#[cfg(windows)]`, with that file's `add_local`, `add_err`, `HUMAN` and `AGENT`:

  | Test | What it does | Asserts |
  |---|---|---|
  | `a_windows_folder_is_stored_without_the_long_path_prefix` | add a folder | the Origin does not start with `\\?\` and leads to the same canonical folder; `sync` stores its page |
  | `a_folder_an_older_version_stored_is_still_a_duplicate` | add a folder, set its stored Origin to the canonical `\\?\` path with SQL, add it again | the error contains `already registered as source` and the row's name |
  | `an_older_row_still_holds_the_posture_floor` | the same row at `high`; `AGENT` adds a subfolder at `low` | `POSTURE_FLOOR_VIOLATION` |
  | `a_very_deep_folder_still_meets_the_posture_floor` | add the parent at `high`; `AGENT` adds a subfolder whose path is longer than 300 characters at `low` | `POSTURE_FLOOR_VIOLATION` |

  In `src/ingest/local.rs`, `a_windows_pattern_may_use_backslashes`, `#[cfg(windows)]`: a `PatternMatcher` with the include `.\guides\*.md` and the exclude `guides\old\` matches `guides/a.md` and not `guides/old/a.md`.

- [ ] **Step 2: Run** `cargo test --locked --lib -- sources ingest::local`. Expected: `comparable_folder` is missing. With only that function added, the first test of the table and the pattern test fail; the other three pass for now, because both sides still carry the prefix.

- [ ] **Step 3: Implement.** First let `classify_origin` store `dunce::simplified(&canon)` and run the tests: now the other three fail, which shows that they guard something. Then:
  - The duplicate check for a folder goes over `load_all_sources` and compares `comparable_folder`; web Origins keep the SQL comparison.
  - `check_local_floor` compares `comparable_folder` on both sides.
  - `CompiledPattern::compile` reads `\` as `/` on Windows, where no file name can hold one.

- [ ] **Step 4: Run** Step 2's command and `cargo test --locked mcp`, then the gate. Expected: pass.

- [ ] **Step 5: Commit** `fix(sources): store Windows folders as C:\ and keep the safety floor across versions`

---

### Task 9: Paths in what Citadel prints

**Files:**
- Modify: `Cargo.toml` (`same-file = "1"` for Windows), `src/impact/scan.rs:61,85-105,161-170`, `src/mcp/mod.rs:124-141`, `src/setup/agents.rs:165-215`, `src/pack/mod.rs:22-23,322-352`
- Test: the same files, `src/pack/tests.rs`, `src/cli/mod.rs:2784`

**Interfaces:** none for later tasks.

**Turns green:** `impact::scan::tests::{walks_in_sorted_order_with_line_numbers, excludes_match_the_relative_path_and_prune_directories, skips_hidden_and_build_directories_large_and_binary_files, an_exclude_may_be_written_as_a_shell_completes_it}`, `prints_affected_pages_with_the_places_that_cite_them` in `tests/impact.rs`, `mcp::safety_tests::loggable_origin_keeps_scheme_host_port_and_path_only`, `cli::tests::skill_install_path_and_force_through_cli`.

- [ ] **Step 1: Write the failing tests.**
  - `src/impact/scan.rs`: `files()` builds its prefix as `shown_path(root, "") + "/"`; `scans_an_explicit_path_even_when_its_name_is_skipped` expects `shown_path(&file, "")`. New, `#[cfg(windows)]`, `windows_paths_are_shown_and_excluded_with_either_slash`: `docs/a.md` and `src/b.md` each cite a URL. With the exclude `.\docs\` only `src/b.md` is found, shown without any `\`; the exclude `C:\docs` is an error, because it could never match a path under PATH.
  - `src/mcp/mod.rs`: the `/srv/notes` line of `loggable_origin_keeps_scheme_host_port_and_path_only` becomes Unix-only. On Windows `C:\notes`, `C:/notes` and `\\server\share\notes` come back as given.
  - `src/setup/agents.rs`: `planned_paths_use_one_kind_of_slash`: for every agent and scope, no path from `skill_targets` and `mcp_targets` for the folder `C:\Users\me` (on Windows; `/home/me` elsewhere) contains the other slash.
  - `src/pack/tests.rs`: `a_hard_link_to_the_database_is_never_overwritten` on every system: `std::fs::hard_link` from `vault.db` to `hard.db` in the vault's folder, then `pack build merge --output <hard.db> --force` fails with `is the vault database`.
  - `src/cli/mod.rs:2784`: `.join("citadel").join("SKILL.md")`. Only the test was wrong.

- [ ] **Step 2: Run** `cargo test --locked --lib -- impact loggable planned_paths hard_link skill_install_path`. Expected on Windows: the new tests fail; `skill_install_path_and_force_through_cli` passes.

- [ ] **Step 3: Implement.**
  - `shown_path` turns `\` into `/` on Windows, root included; the branch for a named file uses it too. On Windows only, `Exclude::parse` reads `\` as `/` and refuses a pattern that starts with a drive letter; elsewhere both can be part of a name.
  - `loggable_origin` returns a path that `is_absolute()` before it tries `Url::parse`.
  - `skill_targets` and `mcp_targets` build paths with `fn under(base: &Path, rel: &str) -> PathBuf`, which joins `rel` part by part.
  - `same_file` on Windows is `same_file::is_same_file(a, b).unwrap_or(false)`. Drop ", on Unix" from the comment of `is_database_file`.
  - The comment "Mixed separators, as `build_plan` produces them" in `tests/windows_setup.rs` keeps only "Mixed separators".

- [ ] **Step 4: Run** Step 2's command, `cargo test --locked --test impact`, `cargo test --locked --lib -- mcp pack setup`, then the gate. Expected: pass.

- [ ] **Step 5: Commit** `fix(paths): print one kind of slash and recognise Windows paths`

---

### Task 10: A cut-short crawl cleans up its browser

**Files:**
- Modify: `src/ingest/browser.rs:139-150,196-234`
- Test: `src/ingest/browser.rs`, `src/ingest/web.rs:2674-2686`

**Interfaces:**
- Produces: `CHROME_TEST_SLOTS` and `chrome_slots(browsers: u32)` move from the tests of `src/ingest/web.rs` to `src/ingest/browser.rs`, the function as `#[cfg(test)] pub(super)`, because both modules launch browsers now.

- [ ] **Step 1: Write the failing test** in `src/ingest/browser.rs`. A stopped server or a cancelled request drops the crawl, and `shutdown` never runs. `a_dropped_browser_leaves_no_profile_behind` (multi-threaded, holding `chrome_slots(1)`): `RenderBrowser::launch` for `http://127.0.0.1:1/` on `OriginRoute::Private`; the folder `browser.profile.path()` exists; after `drop(browser)` it does not.

- [ ] **Step 2: Run** `cargo test --locked --lib -- a_dropped_browser`. Expected: does not compile until `_profile` is renamed to `profile`; after that it FAILS on Windows, because the folder is still there.

- [ ] **Step 3: Implement `Drop for RenderBrowser`**, the same on every system: stop the handler; when `browser.try_wait()` says it still runs, `browser.get_mut_child()` and `inner.start_kill()`; poll `try_wait()` every 10 ms; then delete the profile, retried every 20 ms because Chrome's helper processes let go of their files a moment later. `SHUTDOWN_STEP_TIMEOUT` bounds the whole. It blocks on purpose: the program often exits right after. (Measured on Windows: 0.5 s in all; after `shutdown()` the browser has already ended and nothing is waited for.)

- [ ] **Step 4: Run** the test, `cargo test --locked --lib -- render_js` and `(Get-ChildItem $env:TEMP -Filter citadel-chrome-*).Count` before and after. Expected: pass, and no more folders than before. Then the gate.

- [ ] **Step 5: Commit** `fix(ingest): end the browser and delete its profile when a crawl is cut short`

---

### Task 11: Speed tests that do not depend on the computer

**Files:**
- Modify: `src/testing.rs`
- Test: `src/verify/mod.rs:2344`, `src/ingest/safety/markdown.rs:1300`, `src/changes/signals.rs:1605`

**Interfaces:**
- Produces, in `src/testing.rs`:
  ```rust
  /// Fails when `work` takes more than `times` as long as `reference`, three tries in a row: a busy
  /// computer can spoil one.
  pub(crate) fn assert_time_ratio(what: &str, times: u32, reference: impl Fn(), work: impl Fn());
  /// Under 20 ms a time is mostly noise, so a shorter reference counts as 20.
  fn too_slow(times: u32, reference: Duration, work: Duration) -> bool;
  ```

**Turns green:** `verify::tests::hostile_html_takes_linear_time_and_never_panics` (92 s on Windows against a limit of 60). The other two pass or fail with the load: `many_hidden_regions_and_unterminated_tags_stay_linear` took 1.14 s against a limit of 1 s.

- [ ] **Step 1: Write the failing test** in `src/testing.rs`:

```rust
#[test]
fn quadratic_work_is_too_slow_and_linear_work_is_not() {
    let ms = Duration::from_millis;
    assert!(!too_slow(8, ms(100), ms(480)), "four times the input, linear");
    assert!(too_slow(8, ms(100), ms(1_600)), "four times the input, quadratic");
    assert!(!too_slow(8, ms(1), ms(100)), "too short to tell");
}
```

- [ ] **Step 2: Run** `cargo test --locked --lib -- quadratic_work`. Expected: does not compile. Then implement both functions; it passes.

- [ ] **Step 3: Rewrite the three tests.** Four times the input takes linear work 4 times as long, quadratic work 16 times.

  | Test | Compares | Limit | Measured on Windows |
  |---|---|---|---|
  | `hostile_html_takes_linear_time_and_never_panics` | each unit repeated 6,250 and 25,000 times; the 2,000 random texts stay | 8 | 3.1 to 4.8 |
  | `many_hidden_regions_and_unterminated_tags_stay_linear` | 10,000 and 40,000 regions, 50,000 and 200,000 unterminated tags, both levels | 8 | 3.6 to 4.4 |
  | `the_largest_stored_block_is_matched_quickly`, renamed `matching_a_stored_block_again_costs_what_its_diff_did` | `unified_diff` and `read` on 1,250 lines that all differ; still asserts the counts, now `(1250, 1250)` | 3 | 1.0 to 1.5 |

  The last one is quadratic by nature (every line differs), so it cannot show linear time. It checks what the comment on `settle` in `src/ingest/stored_diff.rs` promises.

- [ ] **Step 4: Run** `cargo test --locked --lib -- hostile_html many_hidden matching_a_stored`, once alone and once while something else keeps the computer busy. Expected: pass both times; `hostile_html…` needs about 30 s instead of 92. Then the gate: from here on every test passes on Windows.

- [ ] **Step 5: Commit** `test: compare speed between two sizes instead of with the clock`

---

### Task 12: Unix-only tests whose behaviour Windows has too

**Files:**
- Modify: `src/shutdown.rs`, `Cargo.toml`
- Test: `tests/shutdown.rs`, `src/ingest/local.rs:950-1380`, `src/daemon/mod.rs:786-940`

**Interfaces:**
- `Cargo.toml`: `[target.'cfg(windows)'.dev-dependencies]` with `windows-sys = { version = "0.61", features = ["Win32_System_Console", "Win32_System_Threading"] }`.

**Turns green:** nothing; these tests did not run on Windows.

- [ ] **Step 1: Run the shutdown tests on Windows.** In `tests/shutdown.rs` drop `#![cfg(unix)]`. On Windows `Server::start` adds `creation_flags(CREATE_NEW_PROCESS_GROUP)`, and `assert_stops_cleanly_on` sends `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child_id)` for either signal: Ctrl-Break is the only one Windows can send to a single program.

- [ ] **Step 2: Run** `cargo test --locked --test shutdown`. Expected: all four fail, because Ctrl-Break ends the program with `0xC000013A` before it can clean up.

- [ ] **Step 3: Implement.** On Windows `wait_for_shutdown_signal` waits for `ctrl_c()` or `tokio::signal::windows::ctrl_break()`, whichever comes first. Say so in the module comment.

- [ ] **Step 4: Run** it again, from PowerShell and from Git Bash. Expected: 4 passed both times.

- [ ] **Step 5: Test folder links in Sources on Windows.** These pass at once: they pin that a junction is treated like a symlink.
  - `src/ingest/local.rs`, `mod symlinks`: `Folders` gets `fn link_dir(&self, target: &str, uri: &str)` on top of `testing::link_dir`. `escaping_dir_link_is_not_walked`, `broken_dir_link_pointing_outside_is_purged`, `link_to_an_ancestor_is_skipped` and `symlinked_root_still_indexes_its_files` use it and run everywhere, and so does the first walk in `Folders::new`. The others link to a file, which needs a right on Windows: they stay `#[cfg(unix)]`, with the helpers only they use.
  - `src/daemon/mod.rs`: `linked_folder`, `an_edit_behind_a_symlink_inside_the_root_affects_its_source` and `the_watcher_reindexes_an_edit_behind_a_symlink` run everywhere, with the links to files and what is asserted about them `#[cfg(unix)]`.

- [ ] **Step 6: Run** `cargo test --locked --lib -- symlinks behind_a_symlink`, then the gate. Expected: pass. To see that they guard something, let `target_inside_root` accept every target once: `escaping_dir_link_is_not_walked` must fail. Undo that.

- [ ] **Step 7: Commit** `fix(shutdown): stop cleanly on Ctrl-Break, and run the link tests on Windows`

---

### Task 13: CI blocks what fails on Windows

**Files:**
- Modify: `.github/workflows/ci.yml`
- Test: `tests/ci_workflows.rs`

- [ ] **Step 1: Write the failing test,** and change the `needs:` line that `ci_workflow_gates_merges_through_one_aggregate_job` expects to `needs: [changes, lint, test, test-lite, lint-windows, test-windows]`.

  The new one is `windows_is_linted_and_tested_before_a_merge`. For each of the two jobs, the text from its name to the next blank line holds `runs-on: windows-latest`, no `continue-on-error`, and a `- run:` line for each of its commands: both clippy commands of the gate in `lint-windows`, `cargo test --locked` in `test-windows`.

- [ ] **Step 2: Run** `cargo test --locked --test ci_workflows`. Expected: these two fail.

- [ ] **Step 3: Add the jobs** after `test-lite`. `needs: changes`, the `if:`, the three `uses:` steps with their pins, `persist-credentials: false` and `save-if` are those of `lint` and `test`; `lint-windows` needs only the `clippy` component. No blank line inside a job. `ci-ok` needs both; `test-macos` stays outside it.

- [ ] **Step 4: Run** Step 2's command, then the gate. Expected: pass. Commit `ci: lint and test on Windows before a merge`

- [ ] **Step 5: Prove it on GitHub.** Push the branch and open a draft pull request. Expected: `lint-windows`, `test-windows` and `ci-ok` pass. The first run has no cache (only `main` saves one), so it takes longer than the 8 to 10 minutes the spec expects.
  - A test that fails only there: look first at short names in `%TEMP%` and at administrator rights (Global Constraints). Fix the cause; never skip the test.
  - If `test-windows` later needs more than 10 minutes with a warm cache, look first at `render_js_without_reachable_browser_is_an_actionable_error`: 143 s on Windows against 35 s elsewhere, because a closed port takes 2 s to answer.

---

### Task 14: Documents, version and the check on the owner's PC

**Files:**
- Modify: `Docs/SPEC.md`, `Docs/PRD.md:115,117`, `README.md:9,142-213`, `Docs/VERIFICATION.md:74,85`, `AGENTS.md`, `Cargo.toml:3`, `Cargo.lock`

- [ ] **Step 1: `Docs/SPEC.md`:**

  | Where | What it must say |
  |---|---|
  | 1: line 13, data paths, files (59 to 66) | Native also on Windows; `%APPDATA%\citadel\citadel\data\`; `daemon.lock` exists on Windows only, holds the lock and is never deleted, `daemon.pid` there only holds the pid |
  | 2: crates and source layout | `dunce`, `junction`, `same-file`, `windows-sys`; `programs.rs`, `windows.rs`, `testing.rs`; `shutdown.rs` also on Ctrl-Break |
  | 4.2 and the `origin` rule at 568 | A junction counts as a symlink; Windows folders are stored as `C:\…`, or `\\?\…` when the path is too long, and are compared without that prefix for duplicates and the safety floor; `\` in a pattern works like `/` on Windows |
  | `sync_claims` (305) | On Windows a process that started after the claim does not hold it |
  | `impact` (676), `pack` (687) | Forward slashes on every system, `\` allowed in `--exclude` on Windows; a hard link to the database is recognised there too |
  | `doctor` (713 to 716) | The process list comes from `ps` or, on Windows, PowerShell; a list it cannot get is `·`, never `✓ 0`; `PATHEXT`, `citadel.exe`; `.cmd` and `.bat` are never run |
  | `skill install`, `setup` (726 to 748) | The link is a junction where Windows refuses symlinks |
  | `update` (767 to 770) | Without a download for the platform it says so before it asks, and names the cargo command |
  | 8.2, 8.3 (866 to 878) | Windows is tested on every change; supported from Windows 11 24H2; no service and no `daemon stop` yet (`taskkill`); the lock; Ctrl-C and Ctrl-Break |
  | 10 (896 to 904, 934) | Two Windows jobs that `ci-ok` needs; out of scope: Windows binaries, self-update and service, planned for 0.13.0 and 0.14.0 |

- [ ] **Step 2: The other documents.**
  - `README.md`: the badge names Windows. The Windows section starts with "Citadel is tested on Windows on every change. There is no prebuilt binary yet, so you build it with Rust's MSVC toolchain", names Windows 11 24H2 or later, and loses NASM (step 2, both `nasm -v` lines, the two sentences about it). Limitations: `daemon install` (run it in a terminal), `daemon stop` (Ctrl-C in that terminal, or `taskkill /PID <pid> /F`), `update` (prints the cargo command; close your agents first).
  - `Docs/PRD.md`: Windows is tested; the prebuilt binary and the background service follow.
  - `Docs/VERIFICATION.md`: the `CHROME=` line also tries `/c/Program Files/Google/Chrome/Application/chrome.exe`, for Git Bash.
  - `AGENTS.md`: the checks gate also runs on Windows, from PowerShell. Lessons, one line each: tests use `testing::LiveProcess` and `testing::link_dir` and stay `cfg(unix)` only for modes, links to files, launchd and systemd; Windows calls live in `src/windows.rs`; look up programs through `programs::candidates`; compare folder Origins through `comparable_folder`; prove speed with `assert_time_ratio`, not with a number of seconds.

- [ ] **Step 3: Version** 0.12.2 in `Cargo.toml`; `cargo check` updates the `citadel` entry in `Cargo.lock`. Run `cargo audit` and the gate. Commit `docs: Windows is tested on every change (0.12.2)`

- [ ] **Step 4: Check on the owner's PC,** in a normal PowerShell window of its own: the variables it sets would make a later `cargo test` fail. This uses a scratch copy: their own installation, home folder and vault are only read.

```powershell
$scratch = "$env:TEMP\citadel-0.12.2"
New-Item -ItemType Directory -Force "$scratch\bin", "$scratch\notes", "$scratch\home\AppData\Roaming", "$scratch\home\AppData\Local" | Out-Null
cargo build --locked; Copy-Item target\debug\citadel.exe "$scratch\bin"
$env:PATH = "$scratch\bin;$env:PATH"; $env:CITADEL_NO_UPDATE_CHECK = "1"
citadel doctor; "exit $LASTEXITCODE"

$realProfile = $env:USERPROFILE; $env:USERPROFILE = "$scratch\home"
citadel setup --agent claude --agent agy --scope global --yes
citadel doctor; "exit $LASTEXITCODE"
$env:USERPROFILE = $realProfile

$env:CITADEL_HOME = "$scratch\vault"
1..3000 | ForEach-Object { [IO.File]::WriteAllText("$scratch\notes\$_.md", "# Page $_`n`nText $_.`n") }
citadel add "$scratch\notes" --name notes
$sync = Start-Process citadel -ArgumentList sync, notes -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 700; "cut short: $(-not $sync.HasExited)"; Stop-Process -InputObject $sync -Force
citadel sync notes
```

  Expected: the first `doctor` ticks both MCP rows (`stdio: citadel mcp`) and exits 0. After `setup` the skill and MCP rows of both agents are ticked, exit 0. `cut short: True`, and the last command says `Synced 'notes': +0 added, ~0 updated, =3000 unchanged`; 0.12.1 said `already syncing; nothing started`. Remove `$scratch` afterwards.

- [ ] **Step 5: Hand over.** Mark the pull request ready, with the output of Step 4 in its description. After the merge the owner pushes the tag `v0.12.2` as `mberetvas`, and upgrades with their agents closed: `cargo install --git https://github.com/mberetvas/citadel --tag v0.12.2 --locked --force`.
