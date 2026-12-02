//! Pre-fork `O_CLOEXEC` / `O_NONBLOCK` Unix pipe setup with RAII `OwnedFd`
//! ownership and guaranteed descriptor allocation outside standard slots 0–2.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::error::{Result, RevolverError};

const FIRST_INTERNAL_FD: RawFd = 3;

pub(super) enum StdioPlan {
    /// Separate pipes for `stdin`, `stdout`, and `stderr`.
    ChildPipes,
    /// `/dev/null` for `stdin` and one merged pipe for `stdout` + `stderr`.
    NullStdinMergedOutput,
}

/// Relocates an owned descriptor to `>= 3` (`F_DUPFD_CLOEXEC`) whenever it
/// landed in standard slots `0..=2` (for example when a host closed `stderr`),
/// preventing `dup2` self-collision (which preserves `FD_CLOEXEC`) and
/// clobbering of internal pipes during child setup.
fn ensure_fd_above_stdio(fd: OwnedFd) -> Result<OwnedFd> {
    let raw = fd.as_raw_fd();
    if raw >= FIRST_INTERNAL_FD {
        return Ok(fd);
    }
    let relocated =
        unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, FIRST_INTERNAL_FD) };
    if relocated < 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "fcntl(F_DUPFD_CLOEXEC, 3) failed: {}",
            io::Error::last_os_error()
        )));
    }
    // Dropping `fd` closes the original low slot while returning the relocated
    // descriptor at >= 3.
    drop(fd);
    Ok(unsafe { OwnedFd::from_raw_fd(relocated) })
}

/// Creates a pipe whose ends have `FD_CLOEXEC` set and are guaranteed to lie
/// at descriptors `>= 3`.
///
/// Uses atomic `pipe2(..., O_CLOEXEC)` where supported by the OS (eliminating
/// any descriptor-inheritance window across concurrent `fork()` calls). On
/// Unix platforms without `pipe2` (such as macOS), callers must hold the
/// crate-internal fork serialization lock around pipe creation and `fork()`.
pub(super) fn create_cloexec_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    let (r, w) = {
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(RevolverError::ProcessSpawn(format!(
                "pipe2(O_CLOEXEC) failed: {}",
                io::Error::last_os_error()
            )));
        }
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    };
    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    let (r, w) = {
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(RevolverError::ProcessSpawn(format!(
                "pipe failed: {}",
                io::Error::last_os_error()
            )));
        }
        let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_cloexec(r.as_raw_fd())?;
        set_cloexec(w.as_raw_fd())?;
        (r, w)
    };
    let r = ensure_fd_above_stdio(r)?;
    let w = ensure_fd_above_stdio(w)?;
    Ok((r, w))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)))]
fn set_cloexec(fd: RawFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "fcntl(F_GETFD) failed: {}",
            io::Error::last_os_error()
        )));
    }
    let rc =
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "fcntl(F_SETFD, FD_CLOEXEC) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

pub(super) fn set_fd_nonblocking(fd: RawFd) -> Result<()> {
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
    Ok(())
}

/// RAII owner of all child and parent pipe ends across `fork()` and the async
/// exec-status wait, guaranteeing zero descriptor leaks on error or
/// cancellation.
pub(super) struct ChildPipeSet {
    stdin_r: Option<OwnedFd>,
    stdin_w: Option<OwnedFd>,
    stdout_r: Option<OwnedFd>,
    stdout_w: Option<OwnedFd>,
    stderr_r: Option<OwnedFd>,
    stderr_w: Option<OwnedFd>,
    merged_stderr: bool,
}

impl ChildPipeSet {
    pub(super) fn prepare(plan: StdioPlan) -> Result<Self> {
        match plan {
            StdioPlan::ChildPipes => {
                let (stdin_r, stdin_w) = create_cloexec_pipe()?;
                let (stdout_r, stdout_w) = create_cloexec_pipe()?;
                let (stderr_r, stderr_w) = create_cloexec_pipe()?;
                set_fd_nonblocking(stdin_w.as_raw_fd())?;
                set_fd_nonblocking(stdout_r.as_raw_fd())?;
                set_fd_nonblocking(stderr_r.as_raw_fd())?;
                Ok(Self {
                    stdin_r: Some(stdin_r),
                    stdin_w: Some(stdin_w),
                    stdout_r: Some(stdout_r),
                    stdout_w: Some(stdout_w),
                    stderr_r: Some(stderr_r),
                    stderr_w: Some(stderr_w),
                    merged_stderr: false,
                })
            },
            StdioPlan::NullStdinMergedOutput => {
                let dev_null = c"/dev/null";
                let raw_null = unsafe {
                    libc::open(
                        dev_null.as_ptr(),
                        libc::O_RDONLY | libc::O_CLOEXEC,
                    )
                };
                if raw_null < 0 {
                    return Err(RevolverError::ProcessSpawn(format!(
                        "open /dev/null failed: {}",
                        io::Error::last_os_error()
                    )));
                }
                let stdin_r = ensure_fd_above_stdio(unsafe {
                    OwnedFd::from_raw_fd(raw_null)
                })?;
                let (stdout_r, stdout_w) = create_cloexec_pipe()?;
                set_fd_nonblocking(stdout_r.as_raw_fd())?;
                Ok(Self {
                    stdin_r: Some(stdin_r),
                    stdin_w: None,
                    stdout_r: Some(stdout_r),
                    stdout_w: Some(stdout_w),
                    stderr_r: None,
                    stderr_w: None,
                    merged_stderr: true,
                })
            },
        }
    }

    /// Duplicates child stdio ends onto descriptors `0`, `1`, and `2`.
    ///
    /// Because every internal descriptor is guaranteed `>= 3`, `dup2` always
    /// receives `oldfd != newfd` and therefore always clears `FD_CLOEXEC` on
    /// descriptors `0..=2` without clobbering any other internal descriptor.
    pub(super) unsafe fn wire_child_stdio(
        &self,
    ) -> std::result::Result<(), ()> {
        let Some(stdin_r) = self.stdin_r.as_ref() else {
            return Err(());
        };
        let Some(stdout_w) = self.stdout_w.as_ref() else {
            return Err(());
        };
        let stderr_raw = if self.merged_stderr {
            stdout_w.as_raw_fd()
        } else {
            match self.stderr_w.as_ref() {
                Some(fd) => fd.as_raw_fd(),
                None => return Err(()),
            }
        };
        unsafe {
            if libc::dup2(stdin_r.as_raw_fd(), libc::STDIN_FILENO) < 0 {
                return Err(());
            }
            if libc::dup2(stdout_w.as_raw_fd(), libc::STDOUT_FILENO) < 0 {
                return Err(());
            }
            if libc::dup2(stderr_raw, libc::STDERR_FILENO) < 0 {
                return Err(());
            }
        }
        Ok(())
    }

    pub(super) fn close_child_ends(&mut self) {
        self.stdin_r.take();
        self.stdout_w.take();
        self.stderr_w.take();
    }

    pub(super) fn close_parent_ends(&mut self) {
        self.stdin_w.take();
        self.stdout_r.take();
        self.stderr_r.take();
    }

    pub(super) fn into_parent_fds(
        mut self,
    ) -> (Option<OwnedFd>, Option<OwnedFd>, Option<OwnedFd>) {
        (
            self.stdin_w.take(),
            self.stdout_r.take(),
            self.stderr_r.take(),
        )
    }
}
