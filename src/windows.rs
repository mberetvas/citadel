//! The Windows calls std has no function for: the crate's only `unsafe` code.

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HANDLE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};

/// What Windows says about the process with one pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Process {
    /// No such process, or it has ended.
    Gone,
    /// `started_at` in Unix seconds.
    Running { started_at: i64 },
    /// Windows will not say, as for another account's process.
    Unknown,
}

/// Look up the process `pid`.
pub(crate) fn process(pid: u32) -> Process {
    // SAFETY: OpenProcess takes plain values and returns a new handle or null.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        // SAFETY: GetLastError only reads this thread's last error.
        return match unsafe { GetLastError() } {
            ERROR_INVALID_PARAMETER => Process::Gone,
            _ => Process::Unknown,
        };
    }
    let process = inspect(handle);
    // SAFETY: the handle is open, ours, and not used after this.
    unsafe { CloseHandle(handle) };
    process
}

/// What the open process `handle` says. The handle stays open.
fn inspect(handle: HANDLE) -> Process {
    // The exit code cannot tell: a program may end with 259, `STILL_ACTIVE`.
    // SAFETY: the caller's handle is open, with the right to synchronize.
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_OBJECT_0 => return Process::Gone,
        WAIT_TIMEOUT => {}
        _ => return Process::Unknown,
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the handle is open, and the four pointers are to live FILETIMEs.
    let read =
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    if read == 0 {
        return Process::Unknown;
    }
    Process::Running {
        started_at: unix_secs(created),
    }
}

/// A `FILETIME` counts 100 ns ticks from 1601.
fn unix_secs(time: FILETIME) -> i64 {
    let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks / 10_000_000) as i64 - 11_644_473_600
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::current_unix_secs;
    use crate::testing::LiveProcess;

    #[test]
    fn this_process_is_running_since_its_start() {
        let Process::Running { started_at } = process(std::process::id()) else {
            panic!("this process is running");
        };
        let age = current_unix_secs() - started_at;
        assert!((0..86_400).contains(&age), "started {age} s ago");
    }

    #[test]
    fn a_pid_no_process_has_is_gone() {
        assert_eq!(process(u32::MAX - 3), Process::Gone);
    }

    #[test]
    fn a_process_is_running_until_it_ends() {
        let mut child = LiveProcess::start();
        let pid = u32::try_from(child.pid()).expect("pid");
        assert!(matches!(process(pid), Process::Running { .. }));
        child.end();
        assert_eq!(process(pid), Process::Gone);
    }
}
