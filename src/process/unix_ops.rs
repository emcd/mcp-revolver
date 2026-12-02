//! Low-level Unix `waitid(WNOWAIT)`, process-group signalling, reaping, and
//! child-side async-signal-safe status reporting primitives.

use std::io;
use std::os::fd::RawFd;

use crate::process::{
    GroupProbeOutcome, GroupSignal, PollExitOutcome, ReapOutcome,
};

pub(super) fn poll_exit_nonreaping(pid: i32) -> PollExitOutcome {
    if pid <= 0 {
        return PollExitOutcome::LostProof(libc::EINVAL);
    }
    loop {
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut siginfo,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            return PollExitOutcome::LostProof(errno);
        }
        let observed_pid = siginfo_pid(&siginfo);
        return if observed_pid == 0 {
            PollExitOutcome::Running
        } else {
            let status = siginfo_status(&siginfo);
            PollExitOutcome::Exited(status)
        };
    }
}

pub(super) fn signal_group(
    pgid: i32,
    sig: GroupSignal,
) -> std::result::Result<(), i32> {
    if pgid <= 0 {
        return Err(libc::EINVAL);
    }
    let signum = match sig {
        GroupSignal::Term => libc::SIGTERM,
        GroupSignal::Kill => libc::SIGKILL,
    };
    let rc = unsafe { libc::kill(-pgid, signum) };
    if rc == 0 {
        return Ok(());
    }
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if errno == libc::ESRCH {
        Ok(())
    } else {
        Err(errno)
    }
}

pub(super) fn try_reap(pid: i32) -> ReapOutcome {
    if pid <= 0 {
        return ReapOutcome::LostProof(libc::EINVAL);
    }
    loop {
        let mut status: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == 0 {
            return ReapOutcome::StillRunning;
        }
        if rc < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::EINTR {
                continue;
            }
            return ReapOutcome::LostProof(errno);
        }
        return ReapOutcome::Reaped(normalize_wait_status(status));
    }
}

pub(super) fn probe_group_at_reap_boundary(pgid: i32) -> GroupProbeOutcome {
    if pgid <= 0 {
        return GroupProbeOutcome::Uncertain(libc::EINVAL);
    }
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc == 0 {
        return GroupProbeOutcome::Present;
    }
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if errno == libc::ESRCH {
        GroupProbeOutcome::Absent
    } else {
        GroupProbeOutcome::Uncertain(errno)
    }
}

fn normalize_wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

#[cfg(target_os = "linux")]
fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    unsafe { info.si_pid() }
}

#[cfg(target_os = "linux")]
fn siginfo_status(info: &libc::siginfo_t) -> i32 {
    let raw = unsafe { info.si_status() };
    if info.si_code == libc::CLD_KILLED || info.si_code == libc::CLD_DUMPED {
        128 + raw
    } else {
        raw
    }
}

#[cfg(not(target_os = "linux"))]
fn siginfo_pid(info: &libc::siginfo_t) -> libc::pid_t {
    info.si_pid
}

#[cfg(not(target_os = "linux"))]
fn siginfo_status(info: &libc::siginfo_t) -> i32 {
    if info.si_code == libc::CLD_KILLED || info.si_code == libc::CLD_DUMPED {
        128 + info.si_status
    } else {
        info.si_status
    }
}

pub(super) unsafe fn write_all_intr(fd: RawFd, bytes: &[u8]) -> bool {
    let mut written = 0usize;
    while written < bytes.len() {
        let n = unsafe {
            libc::write(
                fd,
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };
        if n < 0 {
            if current_errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        written += n as usize;
    }
    true
}

pub(super) unsafe fn report_exec_stage_errno_and_exit(
    err_w: RawFd,
    stage: u8,
) -> ! {
    let errno = current_errno();
    let e = errno.to_ne_bytes();
    let frame = [stage, e[0], e[1], e[2], e[3]];
    unsafe {
        let _ = write_all_intr(err_w, &frame);
        libc::_exit(127);
    }
}

#[cfg(target_os = "linux")]
fn current_errno() -> i32 {
    unsafe { *libc::__errno_location() }
}

#[cfg(target_os = "macos")]
fn current_errno() -> i32 {
    unsafe { *libc::__error() }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn current_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}
