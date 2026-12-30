//! Helpers that several test modules share.

use std::process::{Child, Command, Stdio};

/// Another process of this user, running until `end` or the drop.
pub(crate) struct LiveProcess(Child);

impl LiveProcess {
    /// `sort` with a piped stdin: every system has it, and it waits for its input.
    pub(crate) fn start() -> Self {
        let child = Command::new("sort")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sort");
        Self(child)
    }

    pub(crate) fn pid(&self) -> i64 {
        i64::from(self.0.id())
    }

    /// Kill and wait; the handle stays open, so Windows cannot give the pid away.
    pub(crate) fn end(&mut self) {
        // Both fail only for a process that is already gone, which is the goal.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for LiveProcess {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_live_process_runs_until_it_is_ended() {
        let mut process = LiveProcess::start();
        std::thread::sleep(Duration::from_millis(200));
        assert!(process.0.try_wait().expect("try_wait").is_none(), "running");
        process.end();
        assert!(process.0.try_wait().expect("try_wait").is_some(), "ended");
    }
}
