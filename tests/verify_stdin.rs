//! `citadel verify -` run as a process, reading the answer from stdin.

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn verify_reads_the_answer_from_stdin_and_exits_one_when_a_quote_is_not_there() {
    let home = tempfile::tempdir().expect("vault tempdir");
    let mut child = Command::new(env!("CARGO_BIN_EXE_citadel"))
        .args(["verify", "-"])
        .env("CITADEL_HOME", home.path())
        .env("CITADEL_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn citadel");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"> these words are stored nowhere\n")
        .expect("write answer");
    let output = child.wait_with_output().expect("wait");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "missing   \"these words are stored nowhere\"\n\
         1 checked: 0 verified, 0 outdated, 0 removed, 1 missing; 0 skipped\n"
    );
    assert!(!home.path().join("vault.db").exists());
}
