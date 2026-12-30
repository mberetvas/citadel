# Full Windows support: tested on every change, installable without Rust, with a background service

Date: 2026-12-30. Status: approved by the owner on 2026-12-30. Added after that, while planning
release 1: the safety floor and the patterns in 1.8, and Ctrl-Break and the third speed test in 1.10.
Base: `main` at `658c1d6`, version 0.12.1.

## Intent and why

The owner asked for "full windows support with proper ci so citadel support windows, Linux and
macOS". It started on a Windows PC where `citadel doctor` called a working setup broken and
`citadel update` refused to run.

Both have the same cause: nothing runs Citadel's tests on Windows, so its problems only show up
on a user's PC. Everything below was reproduced on Windows 11 (build 26300) from a normal,
non-administrator account, with `main` or a throwaway copy of it.

| # | What goes wrong on Windows today | Seen as |
|---|---|---|
| 1 | No change is tested on Windows | No CI job runs there. The tests do not compile (10 errors); in a copy with those fixed, 44 of 1,201 fail. PR #63 merged Windows tests without the code they test |
| 2 | `doctor` calls a working setup broken | `stdio: citadel mcp — command not found` while four such processes run: it looks for a file named `citadel`, never `citadel.exe` |
| 3 | `setup` and `skill install` fail | os error 1314: a normal account may not create symbolic links |
| 4 | There is no download, and `update` says so only after its question | `unsupported platform for prebuilt self-update: windows/x86_64`, after `[y/N]: y` |
| 5 | A Sync that was cut short blocks its Source for up to 6 hours | `pid_is_running` always answers yes |
| 6 | The daemon cannot be managed | `status` says `pid 0`, `stop` fails after 5 s, `install` is unsupported |
| 7 | `daemon start` hangs the program that called it | `citadel daemon start \| cat` was still waiting after 25 s. Coding agents call commands this way |
| 8 | `doctor` ticks what it never checked | `✓ 0 daemon processes` while one was running: it asks `ps`, which Windows does not have |
| 9 | Paths come out wrong | Folder Sources are stored as `\\?\C:\…`, `impact` prints `C:\docs\a/b.md`, the audit log turns `C:\notes` into `c://\notes` |
| 10 | A cut-short `render_js` crawl leaves its browser profile behind | 13 `citadel-chrome-*` folders in `%TEMP%` after one test run |

## Goals

1. Everything Citadel does on macOS and Linux also works on Windows: `setup`, `doctor`, web
   Syncs (rendered pages included), folder Sources, the Web UI, MCP, packs, `update` and the
   background service. The few things that stay different are listed near the end.
2. No change merges until it passes on Windows.
3. A Windows user installs and upgrades without Rust or a C++ compiler.
4. No step needs administrator rights.
5. macOS and Linux keep working as they do now. Only two messages change there (1.7, 3.3).

## Non-goals

- Signing the program, or publishing it through winget, Scoop or an installer.
- A native ARM64 build: Windows 11 on ARM runs the x64 one.
- A true Windows service: it needs administrator rights to install.
- Windows containers. The Docker image stays Linux.
- Making `test-macos` block merges: PR #66 decided that.

## Anti-goals

- A window that stays open because of the daemon.
- A check that reports success for something it could not look at.
- A stop that cuts a Sync off half-way, or a daemon started beside its service.
- A Windows CI job that is allowed to fail.
- A Windows branch that changes what the other systems do.

## Constraints

- `AGENTS.md` and `REVIEW.md`: red test first, one atomic task per commit, the checks gate,
  Sources only through `SourceLifecycle`, the daemon only through its service manager and only
  for this vault, `Docs/SPEC.md` kept in sync, the lite build kept working.
- One pull request per release. Every PR that changes the program bumps the version and gets
  its own tag, which the owner pushes as `mberetvas`.
- **Supported Windows:** 64-bit Windows 11 24H2 (build 26100) or later, and Windows Server 2025,
  which CI runs on. Microsoft no longer updates older Windows 11 versions
  ([Home and Pro](https://learn.microsoft.com/en-us/lifecycle/products/windows-11-home-and-pro),
  [Enterprise](https://learn.microsoft.com/en-us/lifecycle/products/windows-11-enterprise-and-education)).
  Windows 10 22H2 should work but is not tested.
- GitHub's Windows runners are free for this public repository and run as administrator.
  Symbolic links therefore succeed there, so a test of the fallback has to force the failure.
- The Actions cache is near its 10 GB limit (9.3 GB, about 2.1 GB per generation).
- Published releases are immutable, and one failed platform stops the whole release.
- Windows' built-in PowerShell is 5.1, which has no `&&`.

## Approaches

| | What it does | What it trades off |
|---|---|---|
| A. In place, in three releases | Windows gets its own branch in the roughly ten places where the code already splits by system. First tests and fixes, then download and `update`, then the background service | `cargo install` stays the only way to install until release 2 |
| B. Reorganise first | Move all system-specific code into one platform module, then add Windows | Tidier, but it rewrites working macOS and Linux daemon code before Windows gains anything |
| C. Download first | Publish a Windows program at once, repair the rest later | The quickest install, but of a program whose setup, `doctor` and daemon are known to be broken |

**Picked: A** (owner's decision).

Keeping the daemon's window away (3.1) had alternatives of its own. `conhost.exe --headless`
works, but it is undocumented, hides the exit code, leaves the daemon running when its task is
ended, and security tools flag it
([Elastic](https://www.elastic.co/guide/en/security/current/proxy-execution-via-console-window-host.html),
[Splunk](https://research.splunk.com/endpoint/d5039508-998d-4cfc-8b5e-9dcd679d9a62/)). A second,
windowless program would have to be built, shipped and updated beside the first.

## Measured facts the design relies on

On the PC described above, with Rust 1.100.1:

- **Locks.** A file locked with `File::try_lock` cannot be read through another handle (os error
  33). This causes 19 of the 44 failures.
- **Junctions** (Windows' other kind of folder link) need no rights. `is_symlink()` is true for
  them, and `read_link` and `canonicalize` work. `remove_file` fails on one (os error 5);
  `remove_dir` removes the link and leaves its target alone. std's `junction_point` is still
  unstable; the `junction` crate (2.1.0) works and adds nothing else to `Cargo.lock`.
- **A running program** cannot be replaced (os error 5) but can be renamed, after which a new
  file can take its name.
- **The hang.** A child process inherits its caller's pipe even when its own output goes to a
  file. Marking Citadel's three standard handles as not inheritable before the spawn cured it:
  12.5 s became 0.4 s, and children that should share the output still did. std's
  `inherit_handles` is still unstable.
- **Task Scheduler.** A normal account may register a task for itself: a trigger at its own
  sign-in, run only while signed in, no raised rights. Running while signed out (`S4U`) is refused.
- **Its window.** A console program started by a task opens a Terminal window that stays. With
  the manifest setting of 3.1 none appeared, and in a terminal the program behaved as usual.
- **Its restarts.** `RestartOnFailure` ignores exit codes: a program that exited with 3 was not
  restarted in three minutes. A trigger that repeats every minute did restart it, and with
  `IgnoreNew` it never started a second copy beside a running one.
- **Ending a task** ends its program. A disabled task neither triggers nor runs by hand. Paths
  with spaces and accents survive the XML definition.
- **NASM** is not needed to build: rustls already selects prebuilt objects. The README still
  asks for it.
- **A cargo-built `citadel.exe`** needs `VCRUNTIME140.dll`, which a fresh PC may not have. A
  release build of 0.12.1 with `+crt-static` needs only Windows' own libraries, and its HTTPS and
  database work.
- **Edge** is enough for `render_js`.
- **PowerShell downloads** carry no "from the internet" mark, and `tar.exe` is part of Windows.

## Design

### Release 1, version 0.12.2: correct on Windows, and tested there on every change

**1.1 CI**

- `.gitattributes` with `* text=auto eol=lf`, so a Windows checkout has the bytes that tests
  compare and builds embed. A checkout made before it has to be refreshed once.
- Two new jobs on `windows-latest`: `lint-windows` runs both clippy commands, `test-windows` runs
  `cargo test --locked`. Same action pins, credentials and cache rules as the other jobs (only
  `main` saves caches). The lite build is linted on Windows; its tests run on Linux only.
- `ci-ok` needs both. `test-macos` stays outside it.
- Expected wait for a merge: 8 to 10 minutes instead of about 3. If a job takes longer than 10
  with a warm cache, make the tests faster or split the job; do not make it optional.
- `tests/ci_workflows.rs` pins the new jobs.

**1.2 Finding programs** (`resolve_stdio_command` in `src/doctor/setup.rs`, the browser search in
`src/ingest/browser.rs`)

- A name or absolute path without an extension is tried with each extension in `PATHEXT`
  (`.COM;.EXE;.BAT;.CMD` when unset), in that order. One that already ends in such an extension
  is looked up as written. A file without an extension is not a program.
- `citadel.exe` in any letter case is Citadel. `.cmd` and `.bat` files are never run: `doctor`
  says "version not checked", as for `docker`.
- `tests/windows_setup.rs`, merged with PR #63, already states these rules and those of 1.3.
  Repair the fields it lacks rather than rewriting it.

**1.3 Skill links** (`src/fsutil.rs`)

- `create_dir_symlink` tries a symbolic link and, when Windows refuses for lack of rights (os
  error 1314), makes a junction.
- If the junction fails too (a home folder on a network share), the error says so and names
  Windows' Developer Mode as the way out.
- `remove_existing_path` removes a folder link of either kind without touching its target.

**1.4 Home folder.** `doctor`, `setup` and `skill install` use `std::env::home_dir()`:
`USERPROFILE` on Windows, the same answer as now elsewhere. Tests can then point it at a scratch
folder. They cannot today, so two `doctor` tests read the real home folder and fail.

**1.5 Daemon lock** (`src/daemon/mod.rs`)

- On Windows the lock moves to a second file, `daemon.lock`, which is never deleted.
  `daemon.pid` holds the pid, readable by all, and is removed on exit as now. Status reads both
  and creates neither.
- macOS and Linux keep locking `daemon.pid`.
- A daemon from an older version still locks `daemon.pid`. A start that finds that file locked
  reports "already running".

**1.6 Interrupted Syncs** (`src/sources/claim.rs`)

- On Windows a claim's holder counts as running when that process exists, has not ended, and did
  not start after the claim was taken (with two minutes of slack for clock corrections).
- The start time matters because Windows hands out old process ids again soon: with the 308
  programs running on the test PC, an old id had about a 1 in 20 chance of naming another one.
- When Windows will not say (another account's process), it counts as running. The 6-hour limit
  stays as the backstop.
- The Windows calls go through `windows-sys`, already in `Cargo.lock`, in one small module that
  holds the crate's only `unsafe` code.

**1.7 What `doctor` and `update` say**

- `doctor` lists Citadel's processes on Windows through PowerShell's `Get-CimInstance
  Win32_Process` (about 1.2 s). On every system, a list it cannot get reads `· could not list
  citadel processes`, never `✓ 0`.
- Where no download exists for a platform, `update` says so before it asks anything and names the
  command that works: `cargo install --git https://github.com/mberetvas/citadel --tag vX.Y.Z
  --locked --force`. On Windows it adds that agents using Citadel must be closed first, because
  cargo cannot replace a running program. `update --check` still reports the version. The
  version row in `doctor` names the same command.
- Until release 3, a failed `daemon stop` and the restart after an update name
  `taskkill /PID <pid> /F`, and the service row reads "background service not supported on
  Windows yet".

**1.8 Paths**

- A folder Source is stored and shown as `C:\…` wherever Windows accepts that form (`dunce`,
  already in `Cargo.lock`). The check for a folder that is already a Source compares folders, not
  text, so one stored by an older version is still recognised. The safety floor for agents (no
  weaker settings for a folder inside or around an existing Source) compares them the same way.
  Existing rows are not rewritten.
- Patterns typed the Windows way work: `--exclude .\docs\` and `--include guides\*.md` mean the
  same as with `/`. Today they match nothing and say nothing.
- `impact` prints forward slashes on every system, as Page addresses do.
- `loggable_origin` (`src/mcp/mod.rs`) recognises a Windows path before it tries to read a URL.
- `doctor` and `setup` print agent file paths with one kind of slash.
- `pack` recognises a hard link to the same file on Windows (`same-file`, already in
  `Cargo.lock`).

**1.9 Browser profile.** A crawl that is cut short ends its browser, waits for it to exit, and
then deletes the profile folder: Windows does not delete files that are open.

**1.10 Tests**

| Cause of failure | Tests | Fixed by |
|---|---|---|
| Locked `daemon.pid` cannot be read | 19 | 1.5; the test doubles that hold the lock use the same helper as the code |
| Symbolic links refused | 6 | 1.3 |
| Slashes and absolute paths | 7 | 1.8 |
| Dead processes counted as running | 2 | 1.6 |
| Real home folder read; `.exe` not found | 3 | 1.4, 1.2 |
| `update` knows no Windows target | 1 | 1.7 now, 2.2 later |
| CRLF checkout | 1 | 1.1 |
| Unix-only assumption in the test | 2 | a Windows variant, or Unix-only with the reason |
| Time limit too tight for a Windows debug build | 3 | compare the growth between two input sizes instead of seconds: two of the tests are there to prove linear time. The third is quadratic by nature, so it is compared with the diff that made its input |

- Of the tests that run only on Unix, port those whose behaviour exists on Windows: command
  lookup, file helpers, a link that leaves a folder Source's root (junctions included),
  shutdown. Permission bits, launchd and systemd stay Unix-only. The only stop signal a test can
  send to one program on Windows is Ctrl-Break, so 0.12.2 already stops cleanly on it.
- No test may depend on the rights of the account that runs it.

**1.11 Documents.** SPEC (`doctor`, `update`, 8.2, CI, out of scope, source layout), PRD section 5,
the README's Windows section (tested; NASM step gone), the Chrome paths in VERIFICATION, and
lessons in `AGENTS.md`.

**Done when:** both Windows jobs are green and required in this release's own PR, and on the
owner's PC, from a normal terminal, the full checks gate passes, `citadel doctor` ticks both MCP
rows and exits 0, `citadel setup` succeeds, and a Source whose Sync was killed syncs again at once.

### Release 2, version 0.13.0: download and `citadel update`

**2.1 Build and pack** (`.github/workflows/release.yml`)

- A fourth matrix row builds `x86_64-pc-windows-msvc` on `windows-latest`. The steps run in bash
  on every runner.
- The archive follows the existing contract: `citadel-vX.Y.Z-x86_64-pc-windows-msvc.tar.gz` with
  `citadel.exe` at its root. One format keeps the checksums, the attestation and `update` as
  they are.
- The program carries its own C runtime: `RUSTFLAGS: -C target-feature=+crt-static` in the Windows
  jobs of both workflows, so CI tests the kind of build that ships. `.cargo/config.toml` is no
  place for it: git ignores that file, and `make build RUNTIME=container` overwrites it.
- Before uploading, the Windows job unpacks its archive, runs `citadel.exe --version`, and fails
  if the program still needs `VCRUNTIME140.dll`.
- The workflow runs only on a tag, and one failure stops the release for every platform. So the
  PR first proves these steps on a Windows runner with a temporary job, removed before merging.

**2.2 `citadel update`** (`src/update/mod.rs`)

- It knows the Windows target and the name `citadel.exe`.
- To replace itself it unpacks the new program beside the old one, renames the running
  `citadel.exe` to `citadel.exe.old-<pid>`, and renames the new one into place. If that last step
  fails it renames the old one back; if even that fails, it says where the working copy is.
- Renames are retried for up to 3 s, because virus scanners briefly hold a new program.
- Where it may not write (`C:\Program Files`), it says to use an administrator terminal.
- The next interactive command deletes `citadel.exe.old-*` files no longer in use. As with the
  update notice, `mcp`, `serve`, `doctor` and anything with `--json` leave them alone.

**2.3 Installing** (README)

- PowerShell 5.1 steps: find the latest tag, download the archive and `checksums.sha256`, compare
  the hash, unpack into `%LOCALAPPDATA%\Programs\citadel`, and add that folder to the user's
  `PATH`. No administrator rights. Installing from source stays documented as the other way.
- Moving to 0.13.0 takes the old way once more, or the download. From then on `citadel update`
  works.

**2.4 Documents.** SPEC (artifacts, `update`, 8.2, release table and steps: five archives), PRD
section 5, README. `tests/ci_workflows.rs` replaces "Windows is out of scope" with the new contract.

**Done when:** the release lists five archives, and on the owner's PC the README steps install a
working program, and a local build with a lower version number updates itself to 0.13.0 while a
`citadel mcp` runs from the same file.

### Release 3, version 0.14.0: the background service

**3.1 No window**

- A `build.rs` embeds a manifest with `consoleAllocationPolicy` set to `detached`, Microsoft's
  [documented setting](https://learn.microsoft.com/en-us/windows/console/console-allocation-policy)
  for console programs that need no window of their own. In a terminal nothing changes.
- Windows versions before 11 24H2 ignore it. There a daemon that the task starts lets go of its
  console at once: the window closed after a tenth of a second in a test.
- Any console program that the daemon starts gets `CREATE_NO_WINDOW`.

**3.2 Starting without a service.** `OsProcess::spawn` marks the standard handles as not
inheritable, then starts the daemon with `CREATE_NO_WINDOW` and `CREATE_NEW_PROCESS_GROUP`. The
caller gets its prompt back at once, and closing its terminal does not end the daemon.

**3.3 Stopping.** Windows has no `SIGTERM`, so the request is a file.

- `citadel daemon stop` writes `daemon.stop` in the vault's data folder, holding the pid it
  addresses. The daemon looks for it every 250 ms, obeys only its own pid, deletes the file, and
  then does what it does on `SIGTERM`. It also deletes a leftover when it starts.
- The rest is unchanged: finish the running Syncs without a time limit, say what is being waited
  for, and let Ctrl-C end only the wait.
- A daemon older than 0.14.0 (`daemon.json` holds its version) would never answer. `stop` then
  says so and names `taskkill /PID <pid> /F`.
- On Windows `ui`, `serve` and a foreground daemon also stop cleanly when their terminal window is
  closed. (On Ctrl-Break they do since 0.12.2.)
- Messages say "asked to stop" instead of "SIGTERM" on every system.

**3.4 The sign-in task.** A third service manager, `TaskScheduler`, beside `Launchd` and `Systemd`
in `src/daemon/service.rs`, behind the same `ServiceManager` port.

| Step | What it does |
|---|---|
| `install` | Stop a running daemon first (see below), write the definition, then `start` |
| `start` | `schtasks /Create /XML <definition> /TN <name> /F`, then `/Run`. Registering again also repairs a deleted or disabled task |
| `stop`, once the daemon has exited | `/Change /DISABLE`, then `/End` |
| Loaded? | `/Query /XML` succeeds and its settings do not say disabled |
| `uninstall` | Stop the daemon that the task started, then `/Delete /F` and remove the definition |

- **When a daemon is already running,** `install` and `uninstall` stop it the way `daemon stop`
  does: they wait for its Syncs, say what they wait for, and on Ctrl-C give up without installing
  or removing anything. `install` stops this vault's daemon however it was started, because it
  holds the lock that the task's daemon needs.
- **When the service belongs to another vault,** `install` moves it here, as on the other systems:
  an account has one service. It then also stops the daemon of the vault that the old definition
  names, but only if the task started that one; `daemon.json` records that. A daemon someone
  started by hand for another vault is left alone.
- **Name:** `citadel-daemon-<user name>`. Task names are shared by all accounts on a PC.
- **Definition:** `citadel-daemon.xml` in `%APPDATA%\citadel\citadel\config\`, UTF-16. It is the
  "service file": whether a daemon is supervised is read from it alone, as on the other systems.
- **Triggers:** the user's own sign-in, and every minute. The second one brings a crashed daemon
  back. `IgnoreNew` keeps it from starting a second one.
- **Settings:** `InteractiveToken`, `LeastPrivilege`, no time limit, also on battery, priority 5
  (Task Scheduler's own default is below normal).
- **Action:** the full path of `citadel.exe` with `--data-dir "<vault>" daemon start --foreground`
  and a hidden option that does two things: let go of the console (3.1), and append the log,
  panics included, to `daemon.log`, because a task has no output of its own.
- `schtasks` answers in the user's language. Read only its exit code and its XML.
- `/Run` is ignored while Task Scheduler still counts the previous run. A `stop` followed at once
  by a `start` must still end with a running daemon.
- When Windows refuses (company policy, or a task made from an administrator terminal), pass its
  message on and name `citadel daemon start --foreground`.

**3.5 `doctor` and messages.** The service rows work as on the other systems. On Windows the
restart hint is `citadel daemon stop; citadel daemon start`, which PowerShell 5.1 accepts. The help
text of `daemon install` names the Windows task.

**3.6 Tests**

- `Supervision` keeps its fakes. The definition is written and read back with spaces, accents,
  `&` and a trailing backslash in the paths.
- One test uses the real Task Scheduler: register a task without triggers under a random name,
  query, disable, register again, delete. It is ignored by default, so `cargo test` never touches
  a developer's tasks, and `test-windows` runs it by name.
- `citadel daemon start` with its output in a pipe returns. A stop request with another pid is
  ignored. `install` waits for a running Sync, and leaves another vault's hand-started daemon alone.

**3.7 Documents.** SPEC 8.2 and 8.3, `CONTEXT.md` ("Supervised daemon" also means a sign-in task),
the README (service, proxy variables on Windows, the differences below), help text, lessons in
`AGENTS.md`.

**Done when**, on the owner's PC, from a normal terminal: `daemon install` starts the daemon with no
window and `doctor` ticks it; it runs again after signing out and in; after `taskkill` it is back
within about a minute; `stop` during a Sync waits for it and the daemon stays off; `start` brings
it back; `citadel daemon start | cat` returns; `citadel update` restarts it on the new version;
`uninstall` leaves no task and no definition.

## Where Windows stays different

1. After `citadel daemon stop` the daemon stays off until `citadel daemon start`, also after
   signing in again. launchd and systemd bring it back at the next sign-in.
2. A crashed daemon is back within a minute, not within seconds.
3. Signing out ends the daemon without warning. The next start picks up an interrupted Sync.
4. After an update, the old program file stays until the next command.
5. Started from a shortcut, `citadel ui` shows no window that could be closed to stop it.
6. Before Windows 11 24H2, a window flashes briefly at sign-in.
7. The program is not signed. Downloaded with a browser instead of PowerShell, Windows may warn
   about it.

## Calls made while writing

The owner decided on approach A. These are the author's, for the owner to check:

- Windows 10 is not tested (Constraints).
- Differences 1, 2, 5 and 7 above are accepted rather than worked around.
- The crate gets its first `unsafe` code: three short Windows calls in one module (1.6, 3.1, 3.2).
  The alternatives are slower helper programs whose output is translated.
- One new crate, `junction`.
- The Windows jobs do not run the lite build's tests (1.1).
- The daemon's stop messages change wording on every system (3.3).
- On Windows `daemon install` and `uninstall` wait for a running Sync. launchd and systemd cut it
  off after 20 and 90 seconds (3.4).

## Left to the builder

Names of helpers, modules and the hidden option; exact message wording; retry delays; how tests
force a refused symbolic link; which Unix-only tests are worth porting beyond those named; the order
of commits within a release.
