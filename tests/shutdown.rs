//! `citadel ui`, `serve` and the foreground daemon stop cleanly on the signals a terminal and
//! a service manager send.
//! Windows can send a single program only Ctrl-Break, so there it stands for both.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::tempdir;

const SERVE: &[&str] = &["serve", "--bind", "127.0.0.1:0"];
const DAEMON: &[&str] = &["daemon", "start", "--foreground"];

/// Kills the server when an assertion fails before it stopped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    fn start(args: &[&str], vault: &Path, stdout: Stdio, stderr: Stdio) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_citadel"));
        // Ctrl-Break goes to a process group: this one holds the server and nothing else.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        );
        Self(
            command
                .args(args)
                .env("CITADEL_HOME", vault)
                .env("CITADEL_NO_UPDATE_CHECK", "1")
                .env("RUST_LOG", "info")
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
                .expect("spawn citadel"),
        )
    }

    fn assert_stops_cleanly_on(&mut self, signal: &str) {
        send(signal, self.0.id());
        let status = wait_for("the server to stop", || self.0.try_wait().expect("wait"));
        // A process the signal itself ended has no exit code.
        assert_eq!(status.code(), Some(0), "{signal}: {status}");
    }
}

#[cfg(unix)]
fn send(signal: &str, pid: u32) {
    let sent = Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
        .expect("kill");
    assert!(sent.success());
}

#[cfg(windows)]
fn send(_signal: &str, pid: u32) {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

    // SAFETY: the call takes two numbers and no pointers.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(found) = poll() {
            return found;
        }
        assert!(Instant::now() < deadline, "still waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// An answer shows that the server is up and listening for signals.
fn assert_answers(addr: &str) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    write!(
        stream,
        "GET /api/sources HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("answer");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

/// The address `citadel serve` logs when it listens.
fn serve_address(log: impl Read) -> String {
    BufReader::new(log)
        .lines()
        .map(|line| line.expect("log line"))
        .find(|line| line.contains("citadel serve listening"))
        .and_then(|line| {
            let (_, rest) = line.split_once("bind=")?;
            rest.split_whitespace().next().map(str::to_string)
        })
        .expect("the address in the log")
}

/// The daemon opens the vault after it started to listen for signals.
fn wait_for_daemon(vault: &Path) {
    wait_for("the daemon to open the vault", || {
        vault.join("vault.db").exists().then_some(())
    });
}

#[test]
fn ui_stops_cleanly_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let vault = tempdir().expect("tempdir");
        let mut server = Server::start(
            &["ui", "--no-open", "--port", "0"],
            vault.path(),
            Stdio::piped(),
            Stdio::null(),
        );
        let mut line = String::new();
        BufReader::new(server.0.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("read the address");
        assert_answers(line.trim().rsplit("http://").next().expect("address"));
        server.assert_stops_cleanly_on(signal);
    }
}

#[test]
fn serve_stops_cleanly_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let vault = tempdir().expect("tempdir");
        let mut server = Server::start(SERVE, vault.path(), Stdio::null(), Stdio::piped());
        // The log stays open: a server whose log reader is gone is another test.
        let mut log = server.0.stderr.take().expect("stderr");
        assert_answers(&serve_address(&mut log));
        server.assert_stops_cleanly_on(signal);
    }
}

#[test]
fn foreground_daemon_stops_cleanly_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let vault = tempdir().expect("tempdir");
        let mut daemon = Server::start(DAEMON, vault.path(), Stdio::null(), Stdio::null());
        wait_for_daemon(vault.path());
        assert!(vault.path().join("daemon.pid").exists());
        daemon.assert_stops_cleanly_on(signal);
        assert!(!vault.path().join("daemon.pid").exists(), "{signal}");
    }
}

/// As in `citadel serve 2>&1 | tee log`, where Ctrl-C can end `tee` first.
#[test]
fn servers_stop_when_nobody_reads_their_log_any_more() {
    let vault = tempdir().expect("tempdir");
    let mut server = Server::start(SERVE, vault.path(), Stdio::null(), Stdio::piped());
    let addr = serve_address(server.0.stderr.take().expect("stderr"));
    assert_answers(&addr);
    server.assert_stops_cleanly_on("-TERM");

    let vault = tempdir().expect("tempdir");
    let mut daemon = Server::start(DAEMON, vault.path(), Stdio::null(), Stdio::piped());
    wait_for_daemon(vault.path());
    drop(daemon.0.stderr.take());
    daemon.assert_stops_cleanly_on("-TERM");
}
