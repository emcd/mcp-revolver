//! Unix process-group launch (`fork` + `setpgid` + `chdir` + `execve`),
//! non-reaping exit observation (`waitid(WNOWAIT)`), and reaping primitives.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::error::{Result, RevolverError};
use crate::process::{
    GroupProbeOutcome, GroupSignal, PollExitOutcome, ReapOutcome,
};

pub(super) enum StdioPlan {
    /// Separate pipes for `stdin`, `stdout`, and `stderr`.
    ChildPipes,
    /// `/dev/null` for `stdin` and one merged pipe for `stdout` + `stderr`.
    NullStdinMergedOutput,
}

pub(super) struct SpawnedUnixProcess {
    pub pid: i32,
    pub stdin: Option<OwnedFd>,
    pub stdout: Option<OwnedFd>,
    pub stderr: Option<OwnedFd>,
}

/// Spawns `executable` directly via `fork` + `setpgid(0, 0)` + `chdir` +
/// `execve(2)` with zero heap allocations after `fork`.
///
/// Because `execve(2)` is invoked directly on the pinned path, the OS never
/// searches `PATH` and never falls back to `/bin/sh` on `ENOEXEC`.
pub(super) fn spawn_execve_group(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdio_plan: StdioPlan,
) -> Result<SpawnedUnixProcess> {
    let c_path = path_to_cstring(executable, "executable path")?;
    let c_cwd = path_to_cstring(cwd, "working directory")?;

    let mut c_args = Vec::with_capacity(args.len() + 1);
    c_args.push(c_path.clone());
    for arg in args {
        c_args.push(CString::new(arg.as_bytes()).map_err(|_| {
            RevolverError::ProcessSpawn(
                "argument contains interior NUL byte".to_string(),
            )
        })?);
    }
    let mut argv_ptrs: Vec<*const libc::c_char> =
        c_args.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut c_envs = Vec::with_capacity(env.len());
    for (k, v) in env {
        let mut entry = Vec::with_capacity(k.len() + 1 + v.len());
        entry.extend_from_slice(k.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        c_envs.push(CString::new(entry).map_err(|_| {
            RevolverError::ProcessSpawn(format!(
                "environment entry '{k}' contains interior NUL byte"
            ))
        })?);
    }
    let mut envp_ptrs: Vec<*const libc::c_char> =
        c_envs.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    let (err_r, err_w) = create_cloexec_pipe()?;
    let mut child_fds =
        ChildPipeSet::prepare(stdio_plan).inspect_err(|_| {
            close_fd(err_r);
            close_fd(err_w);
        })?;

    // SAFETY: All strings, pointer arrays, and file descriptors are prepared
    // before `fork()`. Only async-signal-safe POSIX syscalls run in the child.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let os_err = io::Error::last_os_error();
        close_fd(err_r);
        close_fd(err_w);
        child_fds.close_all();
        return Err(RevolverError::ProcessSpawn(format!(
            "fork failed: {os_err}"
        )));
    }

    if pid == 0 {
        // Child branch: async-signal-safe syscalls only.
        unsafe {
            let _ = libc::setpgid(0, 0);
            if child_fds.wire_child_stdio().is_err() {
                report_exec_errno_and_exit(err_w);
            }
            if libc::chdir(c_cwd.as_ptr()) != 0 {
                report_exec_errno_and_exit(err_w);
            }
            libc::execve(
                c_path.as_ptr(),
                argv_ptrs.as_ptr(),
                envp_ptrs.as_ptr(),
            );
            report_exec_errno_and_exit(err_w);
        }
    }

    // Parent branch: setpgid race-avoidance, close child ends, read exec pipe.
    unsafe {
        let _ = libc::setpgid(pid, pid);
    }
    close_fd(err_w);
    child_fds.close_child_ends();

    let mut errno_buf = [0u8; 4];
    let mut read_total = 0usize;
    while read_total < errno_buf.len() {
        let n = unsafe {
            libc::read(
                err_r,
                errno_buf[read_total..].as_mut_ptr().cast(),
                errno_buf.len() - read_total,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        read_total += n as usize;
    }
    close_fd(err_r);

    if read_total == 4 {
        let child_errno = i32::from_ne_bytes(errno_buf);
        child_fds.close_parent_ends();
        // Reap the failed fork child immediately so it cannot leak a zombie.
        let mut status: libc::c_int = 0;
        unsafe {
            let _ = libc::waitpid(pid, &mut status, 0);
        }
        let os_err = io::Error::from_raw_os_error(child_errno);
        return Err(RevolverError::ProcessSpawn(format!(
            "execve '{}' failed: {os_err} (errno {child_errno})",
            executable.display()
        )));
    }

    let (stdin, stdout, stderr) = child_fds.into_parent_fds()?;
    Ok(SpawnedUnixProcess {
        pid,
        stdin,
        stdout,
        stderr,
    })
}

pub(super) fn poll_exit_nonreaping(pid: i32) -> PollExitOutcome {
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
            return PollExitOutcome::Running;
        }
        return PollExitOutcome::LostProof(errno);
    }
    let observed_pid = siginfo_pid(&siginfo);
    if observed_pid == 0 {
        PollExitOutcome::Running
    } else {
        let status = siginfo_status(&siginfo);
        PollExitOutcome::Exited(status)
    }
}

pub(super) fn signal_group(
    pgid: i32,
    sig: GroupSignal,
) -> std::result::Result<(), i32> {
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
    let mut status: libc::c_int = 0;
    let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    if rc == 0 {
        return ReapOutcome::StillRunning;
    }
    if rc < 0 {
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == libc::EINTR {
            return ReapOutcome::StillRunning;
        }
        return ReapOutcome::LostProof(errno);
    }
    ReapOutcome::Reaped(normalize_wait_status(status))
}

pub(super) fn probe_group_at_reap_boundary(pgid: i32) -> GroupProbeOutcome {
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

unsafe fn report_exec_errno_and_exit(err_w: RawFd) -> ! {
    let errno = current_errno();
    let bytes = errno.to_ne_bytes();
    unsafe {
        let _ = libc::write(err_w, bytes.as_ptr().cast(), bytes.len());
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

fn path_to_cstring(path: &Path, label: &str) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        RevolverError::ProcessSpawn(format!(
            "{label} '{}' contains NUL byte",
            path.display()
        ))
    })
}

fn create_cloexec_pipe() -> Result<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "pipe failed: {}",
            io::Error::last_os_error()
        )));
    }
    for fd in fds {
        if set_cloexec(fd).is_err() {
            close_fd(fds[0]);
            close_fd(fds[1]);
            return Err(RevolverError::ProcessSpawn(
                "fcntl(FD_CLOEXEC) failed".to_string(),
            ));
        }
    }
    Ok((fds[0], fds[1]))
}

fn set_cloexec(fd: RawFd) -> std::result::Result<(), ()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(());
    }
    let rc =
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 { Err(()) } else { Ok(()) }
}

fn close_fd(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            let _ = libc::close(fd);
        }
    }
}

struct ChildPipeSet {
    stdin_r: RawFd,
    stdin_w: Option<RawFd>,
    stdout_r: Option<RawFd>,
    stdout_w: RawFd,
    stderr_r: Option<RawFd>,
    stderr_w: RawFd,
    merged_stderr: bool,
}

impl ChildPipeSet {
    fn prepare(plan: StdioPlan) -> Result<Self> {
        match plan {
            StdioPlan::ChildPipes => {
                let (stdin_r, stdin_w) = create_cloexec_pipe()?;
                let (stdout_r, stdout_w) = match create_cloexec_pipe() {
                    Ok(p) => p,
                    Err(err) => {
                        close_fd(stdin_r);
                        close_fd(stdin_w);
                        return Err(err);
                    },
                };
                let (stderr_r, stderr_w) = match create_cloexec_pipe() {
                    Ok(p) => p,
                    Err(err) => {
                        close_fd(stdin_r);
                        close_fd(stdin_w);
                        close_fd(stdout_r);
                        close_fd(stdout_w);
                        return Err(err);
                    },
                };
                Ok(Self {
                    stdin_r,
                    stdin_w: Some(stdin_w),
                    stdout_r: Some(stdout_r),
                    stdout_w,
                    stderr_r: Some(stderr_r),
                    stderr_w,
                    merged_stderr: false,
                })
            },
            StdioPlan::NullStdinMergedOutput => {
                let dev_null = c"/dev/null";
                let stdin_r = unsafe {
                    libc::open(
                        dev_null.as_ptr(),
                        libc::O_RDONLY | libc::O_CLOEXEC,
                    )
                };
                if stdin_r < 0 {
                    return Err(RevolverError::ProcessSpawn(format!(
                        "open /dev/null failed: {}",
                        io::Error::last_os_error()
                    )));
                }
                let (stdout_r, stdout_w) = match create_cloexec_pipe() {
                    Ok(p) => p,
                    Err(err) => {
                        close_fd(stdin_r);
                        return Err(err);
                    },
                };
                Ok(Self {
                    stdin_r,
                    stdin_w: None,
                    stdout_r: Some(stdout_r),
                    stdout_w,
                    stderr_r: None,
                    stderr_w: stdout_w,
                    merged_stderr: true,
                })
            },
        }
    }

    unsafe fn wire_child_stdio(&self) -> std::result::Result<(), ()> {
        unsafe {
            if libc::dup2(self.stdin_r, libc::STDIN_FILENO) < 0 {
                return Err(());
            }
            if libc::dup2(self.stdout_w, libc::STDOUT_FILENO) < 0 {
                return Err(());
            }
            if libc::dup2(self.stderr_w, libc::STDERR_FILENO) < 0 {
                return Err(());
            }
        }
        Ok(())
    }

    fn close_child_ends(&self) {
        close_fd(self.stdin_r);
        close_fd(self.stdout_w);
        if !self.merged_stderr {
            close_fd(self.stderr_w);
        }
    }

    fn close_parent_ends(&mut self) {
        if let Some(fd) = self.stdin_w.take() {
            close_fd(fd);
        }
        if let Some(fd) = self.stdout_r.take() {
            close_fd(fd);
        }
        if let Some(fd) = self.stderr_r.take() {
            close_fd(fd);
        }
    }

    fn close_all(&mut self) {
        self.close_child_ends();
        self.close_parent_ends();
    }

    fn into_parent_fds(
        mut self,
    ) -> Result<(Option<OwnedFd>, Option<OwnedFd>, Option<OwnedFd>)> {
        let stdin = match self.stdin_w.take() {
            Some(fd) => Some(into_nonblocking_owned_fd(fd)?),
            None => None,
        };
        let stdout = match self.stdout_r.take() {
            Some(fd) => Some(into_nonblocking_owned_fd(fd)?),
            None => None,
        };
        let stderr = match self.stderr_r.take() {
            Some(fd) => Some(into_nonblocking_owned_fd(fd)?),
            None => None,
        };
        Ok((stdin, stdout, stderr))
    }
}

fn into_nonblocking_owned_fd(fd: RawFd) -> Result<OwnedFd> {
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "fcntl(F_GETFL) failed: {}",
            io::Error::last_os_error()
        )));
    }
    let rc =
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "fcntl(F_SETFL, O_NONBLOCK) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(owned)
}
