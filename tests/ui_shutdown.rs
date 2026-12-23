//! `citadel ui` stops cleanly on the signals a terminal and a service manager send.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::tempdir;

/// Kills the server when an assertion fails before it stopped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ui_stops_cleanly_on_sigterm_and_sigint() {
    for signal in ["-TERM", "-INT"] {
        let vault = tempdir().expect("tempdir");
        let mut server = Server(
            Command::new(env!("CARGO_BIN_EXE_citadel"))
                .args(["ui", "--no-open", "--port", "0"])
                .env("CITADEL_HOME", vault.path())
                .env("CITADEL_NO_UPDATE_CHECK", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn citadel ui"),
        );
        let mut line = String::new();
        BufReader::new(server.0.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("read the address");
        let addr = line.trim().rsplit("http://").next().expect("address");

        // An answer shows that the server is up and listening for signals.
        let mut stream = TcpStream::connect(addr).expect("connect");
        write!(
            stream,
            "GET /api/sources HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )
        .expect("request");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("answer");
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");

        let sent = Command::new("kill")
            .args([signal, &server.0.id().to_string()])
            .status()
            .expect("kill");
        assert!(sent.success());

        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = server.0.try_wait().expect("wait") {
                break status;
            }
            assert!(Instant::now() < deadline, "{signal}: still running");
            std::thread::sleep(Duration::from_millis(20));
        };
        // A process the signal itself ended has no exit code.
        assert_eq!(status.code(), Some(0), "{signal}: {status}");
    }
}
