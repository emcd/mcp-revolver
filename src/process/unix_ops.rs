//! Low-level Unix `waitid(WNOWAIT)`, process-group signalling, reaping, and
//! child-side async-signal-safe status reporting primitives.

use std::io;
use std::os::fd::RawFd;

use crate::process::{
    GroupPreReapObservation, GroupProbeOutcome, GroupSignal, PollExitOutcome,
    ReapOutcome,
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

/// Classifies a complete (non-truncated) process-group member PID list while
/// `leader_pid` still pins the group unreaped.
///
/// Requires positively observing `leader_pid` in `pids` to return
/// [`GroupPreReapObservation::LeaderOnly`]; an empty or leader-omitting list is
/// treated as [`GroupPreReapObservation::Unknown`], never as empty.
#[must_use]
pub fn classify_pgrp_members(
    pids: &[i32],
    leader_pid: i32,
) -> GroupPreReapObservation {
    if leader_pid <= 0 {
        return GroupPreReapObservation::Unknown(libc::EINVAL);
    }
    let mut saw_leader = false;
    for &pid in pids {
        if pid <= 0 {
            return GroupPreReapObservation::Unknown(libc::EINVAL);
        }
        if pid == leader_pid {
            saw_leader = true;
        } else {
            return GroupPreReapObservation::DescendantsPresent;
        }
    }
    if saw_leader {
        GroupPreReapObservation::LeaderOnly
    } else {
        GroupPreReapObservation::Unknown(libc::ENOENT)
    }
}

/// Observes process-group membership on macOS via `proc_listpgrppids` while
/// `leader_pid` still pins `pgid` unreaped.
///
/// Treats denied, failed, misaligned, truncated, or leader-omitting results as
/// [`GroupPreReapObservation::Unknown`], never as empty.
#[cfg(target_os = "macos")]
#[must_use]
pub fn observe_group_before_reap(
    pgid: i32,
    leader_pid: i32,
) -> GroupPreReapObservation {
    if pgid <= 0 || leader_pid <= 0 {
        return GroupPreReapObservation::Unknown(libc::EINVAL);
    }

    const INITIAL_SLOTS: usize = 64;
    const MAX_SLOTS: usize = 4096;
    let mut slots = INITIAL_SLOTS;

    loop {
        let mut buf = vec![0 as libc::pid_t; slots];
        let Some(buf_bytes_usize) =
            slots.checked_mul(std::mem::size_of::<libc::pid_t>())
        else {
            return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
        };
        let Ok(buf_bytes) = libc::c_int::try_from(buf_bytes_usize) else {
            return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
        };
        let bytes = unsafe {
            libc::proc_listpgrppids(
                pgid as libc::pid_t,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf_bytes,
            )
        };
        if bytes < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return GroupPreReapObservation::Unknown(errno);
        }
        let Ok(bytes_usize) = usize::try_from(bytes) else {
            return GroupPreReapObservation::Unknown(libc::EIO);
        };
        let pid_size = std::mem::size_of::<libc::pid_t>();
        if bytes_usize > buf_bytes_usize || bytes_usize % pid_size != 0 {
            return GroupPreReapObservation::Unknown(libc::EIO);
        }
        let count = bytes_usize / pid_size;
        if count == slots {
            if slots >= MAX_SLOTS {
                return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
            }
            slots = (slots * 2).min(MAX_SLOTS);
            continue;
        }
        return classify_pgrp_members(&buf[..count], leader_pid);
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn observe_group_before_reap(
    _pgid: i32,
    _leader_pid: i32,
) -> GroupPreReapObservation {
    GroupPreReapObservation::Unsupported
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
