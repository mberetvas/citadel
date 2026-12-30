//! Helpers that several test modules share.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A link to the folder `target`, one that every account may make.
pub(crate) fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("symlink");
    #[cfg(windows)]
    junction::create(target, link).expect("junction");
}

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

/// Fails when `work` takes more than `times` as long as `reference`, three tries in a row: a busy
/// computer can spoil one.
pub(crate) fn assert_time_ratio(what: &str, times: u32, reference: impl Fn(), work: impl Fn()) {
    let timed = |run: &dyn Fn()| {
        let started = Instant::now();
        run();
        started.elapsed()
    };
    let mut slow = Vec::new();
    for _ in 0..3 {
        let (reference, work) = (timed(&reference), timed(&work));
        if !too_slow(times, reference, work) {
            return;
        }
        slow.push((reference, work));
    }
    panic!("{what}: more than {times} times as long as its reference, (reference, work): {slow:?}");
}

/// Under 20 ms a time is mostly noise, so a shorter reference counts as 20.
fn too_slow(times: u32, reference: Duration, work: Duration) -> bool {
    work > reference.max(Duration::from_millis(20)) * times
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quadratic_work_is_too_slow_and_linear_work_is_not() {
        let ms = Duration::from_millis;
        assert!(
            !too_slow(8, ms(100), ms(480)),
            "four times the input, linear"
        );
        assert!(
            too_slow(8, ms(100), ms(1_600)),
            "four times the input, quadratic"
        );
        assert!(!too_slow(8, ms(1), ms(100)), "too short to tell");
    }

    #[test]
    fn a_live_process_runs_until_it_is_ended() {
        let mut process = LiveProcess::start();
        std::thread::sleep(Duration::from_millis(200));
        assert!(process.0.try_wait().expect("try_wait").is_none(), "running");
        process.end();
        assert!(process.0.try_wait().expect("try_wait").is_some(), "ended");
    }
}
