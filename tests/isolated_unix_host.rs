//! Process-isolated Unix host-environment controls exercising library refusal
//! of unsupported `SIGCHLD` auto-reap policies and `fork` pipe relocation when
//! standard descriptor `2` (`stderr`) is closed at spawn time.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use mcp_revolver::error::RevolverError;
use mcp_revolver::process::{
    TeardownOutcome, spawn_child_process, spawn_child_with_registrar,
};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe::{Receiver, Sender};

struct SigchldRestoreGuard {
    previous: libc::sigaction,
}

impl SigchldRestoreGuard {
    fn install(handler: usize, flags: libc::c_int) -> Self {
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut next: libc::sigaction = unsafe { std::mem::zeroed() };
        next.sa_sigaction = handler;
        next.sa_flags = flags;
        unsafe {
            libc::sigemptyset(&mut next.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGCHLD, &next, &mut previous),
                0
            );
        }
        Self { previous }
    }
}

impl Drop for SigchldRestoreGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::sigaction(
                libc::SIGCHLD,
                &self.previous,
                std::ptr::null_mut(),
            );
        }
    }
}

struct ClosedStderrGuard {
    saved: OwnedFd,
}

impl ClosedStderrGuard {
    fn close_stderr() -> Self {
        let dup_fd = unsafe {
            libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 10)
        };
        assert!(dup_fd >= 10, "failed saving stderr fd");
        let saved = unsafe { OwnedFd::from_raw_fd(dup_fd) };
        assert_eq!(unsafe { libc::close(libc::STDERR_FILENO) }, 0);
        Self { saved }
    }
}

impl Drop for ClosedStderrGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::dup2(self.saved.as_raw_fd(), libc::STDERR_FILENO);
        }
    }
}

fn query_sigchld() -> libc::sigaction {
    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut act) },
        0
    );
    act
}

extern "C" fn noop_sigchld_handler(_sig: libc::c_int) {}

#[tokio::test(flavor = "current_thread")]
async fn library_refuses_auto_reap_sigchld_and_relocates_pipes_when_stderr_closed()
 {
    let tmp = TempDir::new().expect("tempdir");
    let script = tmp.path().join("stdio-echo");
    fs::write(
        &script,
        "#!/bin/sh\nread line\nprintf 'OUT:%s\\n' \"$line\"\nprintf 'ERR:%s\\n' \"$line\" >&2\n",
    )
    .expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");
    let env: BTreeMap<String, String> = std::env::vars().collect();

    // 1. Host with SIGCHLD = SIG_IGN: library must refuse before fork without
    // mutating host signal policy.
    {
        let _guard = SigchldRestoreGuard::install(libc::SIG_IGN, 0);
        let err = spawn_child_process(
            &script,
            &[],
            tmp.path(),
            &env,
            Duration::from_millis(500),
        )
        .await
        .err()
        .expect("library must refuse spawning under SIGCHLD = SIG_IGN");
        assert!(
            matches!(err, RevolverError::ProcessSpawn(ref msg) if msg.contains("SIG_IGN")),
            "expected SIG_IGN ProcessSpawn error, got: {err:?}"
        );
        assert_eq!(
            query_sigchld().sa_sigaction,
            libc::SIG_IGN,
            "library must not silently mutate host SIGCHLD policy"
        );
    }

    // 2. Host with SA_NOCLDWAIT: library must refuse before fork without
    // mutating host signal policy.
    {
        let _guard =
            SigchldRestoreGuard::install(libc::SIG_DFL, libc::SA_NOCLDWAIT);
        let err = spawn_child_process(
            &script,
            &[],
            tmp.path(),
            &env,
            Duration::from_millis(500),
        )
        .await
        .err()
        .expect("library must refuse spawning under SA_NOCLDWAIT");
        assert!(
            matches!(err, RevolverError::ProcessSpawn(ref msg) if msg.contains("SA_NOCLDWAIT")),
            "expected SA_NOCLDWAIT ProcessSpawn error, got: {err:?}"
        );
        assert_ne!(
            query_sigchld().sa_flags & libc::SA_NOCLDWAIT,
            0,
            "library must not silently clear host SA_NOCLDWAIT"
        );
    }

    // 3. Host with a custom non-default SIGCHLD handler: library must refuse
    // before fork without mutating host signal policy.
    {
        let handler_addr = noop_sigchld_handler as *const () as usize;
        let _guard = SigchldRestoreGuard::install(handler_addr, 0);
        let err = spawn_child_process(
            &script,
            &[],
            tmp.path(),
            &env,
            Duration::from_millis(500),
        )
        .await
        .err()
        .expect("library must refuse spawning under custom SIGCHLD handler");
        assert!(
            matches!(err, RevolverError::ProcessSpawn(ref msg) if msg.contains("custom signal handler")),
            "expected custom handler ProcessSpawn error, got: {err:?}"
        );
        assert_eq!(
            query_sigchld().sa_sigaction,
            handler_addr,
            "library must not silently replace host custom SIGCHLD handler"
        );
    }

    // 4. Host with fd 2 (stderr) literally closed at spawn time: internal
    // pipes must relocate to >= 3 so dup2 clears FD_CLOEXEC and clobbers zero
    // internal descriptors.
    {
        let _closed_stderr = ClosedStderrGuard::close_stderr();
        let captured_stderr =
            std::sync::Arc::new(std::sync::Mutex::new(None::<Receiver>));
        let capture_slot = std::sync::Arc::clone(&captured_stderr);

        let mut child = spawn_child_with_registrar(
            &script,
            &[],
            tmp.path(),
            &env,
            Duration::from_millis(500),
            move |_pid, stdin_fd, stdout_fd, stderr_fd| {
                let stdin = stdin_fd
                    .map(Sender::from_owned_fd)
                    .transpose()
                    .map_err(|e| format!("stdin: {e}"))?;
                let stdout = stdout_fd
                    .map(Receiver::from_owned_fd)
                    .transpose()
                    .map_err(|e| format!("stdout: {e}"))?
                    .map(BufReader::new);
                let stderr = stderr_fd
                    .map(Receiver::from_owned_fd)
                    .transpose()
                    .map_err(|e| format!("stderr: {e}"))?;
                *capture_slot.lock().expect("stderr slot") = stderr;
                Ok((stdin, stdout, None))
            },
        )
        .await
        .expect("spawn must succeed when host stderr fd 2 is closed");

        let mut child_stdin = child.stdin.take().expect("child stdin");
        child_stdin.write_all(b"PING\n").await.expect("write PING");
        child_stdin.shutdown().await.expect("shutdown stdin");
        drop(child_stdin);

        let mut child_stdout = child.stdout.take().expect("child stdout");
        let mut out_line = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            child_stdout.read_line(&mut out_line),
        )
        .await
        .expect("stdout timeout")
        .expect("read stdout");
        assert_eq!(out_line, "OUT:PING\n");

        let mut child_stderr = captured_stderr
            .lock()
            .expect("stderr slot")
            .take()
            .expect("captured child stderr");
        let mut err_buf = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            child_stderr.read_to_string(&mut err_buf),
        )
        .await
        .expect("stderr timeout")
        .expect("read stderr");
        assert_eq!(err_buf, "ERR:PING\n");

        let outcome = child.teardown(Duration::from_millis(500)).await;
        assert_eq!(outcome, TeardownOutcome::Confirmed { exit_code: Some(0) });
    }
}
