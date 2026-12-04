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
/// Validates the entire slice before returning: any non-positive PID returns
/// [`GroupPreReapObservation::Unknown`] (`EINVAL`), and omitting `leader_pid`
/// returns [`GroupPreReapObservation::Unknown`] (`ENOENT`), never
/// [`GroupPreReapObservation::LeaderOnly`] or
/// [`GroupPreReapObservation::DescendantsPresent`].
#[must_use]
pub fn classify_pgrp_members(
    pids: &[i32],
    leader_pid: i32,
) -> GroupPreReapObservation {
    if leader_pid <= 0 {
        return GroupPreReapObservation::Unknown(libc::EINVAL);
    }
    let mut saw_leader = false;
    let mut saw_descendant = false;
    for &pid in pids {
        if pid <= 0 {
            return GroupPreReapObservation::Unknown(libc::EINVAL);
        }
        if pid == leader_pid {
            saw_leader = true;
        } else {
            saw_descendant = true;
        }
    }
    if !saw_leader {
        return GroupPreReapObservation::Unknown(libc::ENOENT);
    }
    if saw_descendant {
        GroupPreReapObservation::DescendantsPresent
    } else {
        GroupPreReapObservation::LeaderOnly
    }
}

/// Byte size of `struct kinfo_proc` on 64-bit macOS (`x86_64` and `aarch64`),
/// cross-checked by a bounded-size defensive layout check against
/// `KERN_PROC_PID` for the current process before parsing `KERN_PROC_PGRP`
/// buffers.
#[cfg(target_os = "macos")]
const KINFO_PROC_SIZE: usize = 648;
/// Byte offset of `kp_proc.p_pid` inside 64-bit macOS `struct kinfo_proc`.
#[cfg(target_os = "macos")]
const KINFO_PROC_PID_OFFSET: usize = 40;
#[cfg(target_os = "macos")]
const KINFO_PROC_WORDS: usize = KINFO_PROC_SIZE / std::mem::size_of::<u64>();

#[cfg(target_os = "macos")]
fn verify_macos_kinfo_proc_layout(
    deadline: std::time::Instant,
) -> Result<bool, i32> {
    use std::sync::atomic::{AtomicU8, Ordering};

    const UNCHECKED: u8 = 0;
    const VERIFIED: u8 = 1;
    const INVALID: u8 = 2;
    static LAYOUT_STATE: AtomicU8 = AtomicU8::new(UNCHECKED);

    match LAYOUT_STATE.load(Ordering::Acquire) {
        VERIFIED => return Ok(true),
        INVALID => return Ok(false),
        _ => {},
    }
    const {
        assert!(KINFO_PROC_SIZE.is_multiple_of(std::mem::size_of::<u64>()));
        assert!(KINFO_PROC_PID_OFFSET + 4 <= KINFO_PROC_SIZE);
    }
    if std::time::Instant::now() >= deadline {
        return Err(libc::ETIMEDOUT);
    }
    let my_pid = unsafe { libc::getpid() };
    if my_pid <= 0 {
        return Ok(false);
    }
    let mut mib: [libc::c_int; 4] =
        [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, my_pid];
    let mut buf = [0u64; KINFO_PROC_WORDS];
    let mut len = KINFO_PROC_SIZE;
    // Recheck immediately before entering sysctl so preparation time cannot
    // admit a kernel call at or after the cutoff; never cache expiration as a
    // permanent layout mismatch.
    if std::time::Instant::now() >= deadline {
        return Err(libc::ETIMEDOUT);
    }
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        return Err(errno);
    }
    let valid = if len == KINFO_PROC_SIZE {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr().cast::<u8>(),
                KINFO_PROC_SIZE,
            )
        };
        let observed = i32::from_ne_bytes([
            bytes[KINFO_PROC_PID_OFFSET],
            bytes[KINFO_PROC_PID_OFFSET + 1],
            bytes[KINFO_PROC_PID_OFFSET + 2],
            bytes[KINFO_PROC_PID_OFFSET + 3],
        ]);
        observed == my_pid
    } else {
        false
    };
    // Wait-free publication: avoid OnceLock::set blocking on a concurrent
    // initializer while still caching only completed rc == 0 layout checks.
    let next = if valid { VERIFIED } else { INVALID };
    let published = match LAYOUT_STATE.compare_exchange(
        UNCHECKED,
        next,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => next,
        Err(existing) => existing,
    };
    Ok(published == VERIFIED)
}

/// Observes process-group membership on macOS via `sysctl`
/// (`CTL_KERN`, `KERN_PROC`, `KERN_PROC_PGRP`) while `leader_pid` still pins
/// `pgid` unreaped.
///
/// Unlike `proc_listpgrppids` (which omits `zombproc` entries),
/// `KERN_PROC_PGRP` walks `pgrp->pg_members` directly, including unreaped
/// zombies and exiting members. Performs a bounded-size defensive layout check
/// via `KERN_PROC_PID`, enforces `deadline` before buffer allocation and
/// immediately before every `sysctl` entry (including the initial layout probe
/// and each buffer-growth retry; best-effort synchronous bound because an
/// admitted kernel `sysctl` call cannot be preempted mid-call), never caches
/// transient layout-admission expiration or syscall errors as a permanent
/// mismatch, and treats expired cutoffs, layout mismatch, denied, failed,
/// misaligned, truncated, malformed, or leader-omitting results as
/// [`GroupPreReapObservation::Unknown`], never as empty.
#[cfg(target_os = "macos")]
#[must_use]
pub fn observe_group_before_reap(
    pgid: i32,
    leader_pid: i32,
    deadline: std::time::Instant,
) -> GroupPreReapObservation {
    if pgid <= 0 || leader_pid <= 0 {
        return GroupPreReapObservation::Unknown(libc::EINVAL);
    }
    match verify_macos_kinfo_proc_layout(deadline) {
        Ok(true) => {},
        Ok(false) => return GroupPreReapObservation::Unknown(libc::EIO),
        Err(errno) => return GroupPreReapObservation::Unknown(errno),
    }

    const INITIAL_SLOTS: usize = 64;
    const MAX_SLOTS: usize = 4096;
    let mut slots = INITIAL_SLOTS;

    loop {
        if std::time::Instant::now() >= deadline {
            return GroupPreReapObservation::Unknown(libc::ETIMEDOUT);
        }
        let Some(words) = slots.checked_mul(KINFO_PROC_WORDS) else {
            return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
        };
        let Some(cap_bytes) = slots.checked_mul(KINFO_PROC_SIZE) else {
            return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
        };
        let mut buf = vec![0u64; words];
        let mut len = cap_bytes;
        let mut mib: [libc::c_int; 4] = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PGRP,
            pgid as libc::c_int,
        ];
        // Recheck immediately before entering sysctl so buffer allocation and
        // zeroing cannot push kernel entry past the cutoff.
        if std::time::Instant::now() >= deadline {
            return GroupPreReapObservation::Unknown(libc::ETIMEDOUT);
        }
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                4,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno == libc::ENOMEM && slots < MAX_SLOTS {
                slots = (slots * 2).min(MAX_SLOTS);
                continue;
            }
            return GroupPreReapObservation::Unknown(errno);
        }
        if len > cap_bytes || !len.is_multiple_of(KINFO_PROC_SIZE) {
            return GroupPreReapObservation::Unknown(libc::EIO);
        }
        let count = len / KINFO_PROC_SIZE;
        if count == slots {
            if slots >= MAX_SLOTS {
                return GroupPreReapObservation::Unknown(libc::EOVERFLOW);
            }
            slots = (slots * 2).min(MAX_SLOTS);
            continue;
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len)
        };
        let mut pids = Vec::with_capacity(count);
        for entry in bytes.as_chunks::<KINFO_PROC_SIZE>().0 {
            let pid = i32::from_ne_bytes([
                entry[KINFO_PROC_PID_OFFSET],
                entry[KINFO_PROC_PID_OFFSET + 1],
                entry[KINFO_PROC_PID_OFFSET + 2],
                entry[KINFO_PROC_PID_OFFSET + 3],
            ]);
            pids.push(pid);
        }
        return classify_pgrp_members(&pids, leader_pid);
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn observe_group_before_reap(
    _pgid: i32,
    _leader_pid: i32,
    _deadline: std::time::Instant,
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
