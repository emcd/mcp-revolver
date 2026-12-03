//! Pre-restart `--build-with` command runner with bounded output tail,
//! timeout/cancellation support, and identity-anchored process-group cleanup.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

use crate::process::{
    ManagedGroupHandle, PollExitOutcome, SystemProcessOps, TeardownOutcome,
};

/// Maximum captured build output tail in bytes (8 KiB).
pub const BUILD_OUTPUT_TAIL_BYTES: usize = 8 * 1024;

/// Structured outcome of a pre-restart build step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildOutcome {
    /// Whether a build command was executed.
    pub ran: bool,
    /// Process exit code (`0` on success, `124` on timeout/cancel, `1` on
    /// spawn error).
    pub exit_code: i32,
    /// Whether the build timed out before finishing.
    pub timed_out: bool,
    /// Whether the build was cancelled by proxy shutdown.
    pub cancelled: bool,
    /// Bounded UTF-8 tail of combined build `stdout` and `stderr` (<= 8 KiB).
    pub output_tail: String,
    /// Present when build process-group teardown could not be confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teardown_unconfirmed_pgid: Option<i32>,
    /// Diagnostic explanation if build teardown was unconfirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teardown_reason: Option<String>,
}

impl BuildOutcome {
    /// Returns a no-op successful outcome when `--build-with` is unconfigured.
    #[must_use]
    pub const fn skipped() -> Self {
        Self {
            ran: false,
            exit_code: 0,
            timed_out: false,
            cancelled: false,
            output_tail: String::new(),
            teardown_unconfirmed_pgid: None,
            teardown_reason: None,
        }
    }

    /// Reports whether the build succeeded cleanly with confirmed teardown.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.exit_code == 0
            && !self.timed_out
            && !self.cancelled
            && self.teardown_unconfirmed_pgid.is_none()
    }
}

/// Runs `--build-with` in `cwd` using `ambient_env` (never child-scrubbed env)
/// under `build_timeout`, cancelling if `shutdown_rx` turns `true`, and always
/// performing identity-anchored process-group or Job Object cleanup under
/// `shutdown_timeout`.
///
/// On Unix, runs `/bin/sh -c <command>` in its own process group. On Windows,
/// runs pinned system `cmd.exe` (`GetSystemDirectoryW` + `\cmd.exe`,
/// `/d /s /c`) inside its own private, non-inheritable, atomically associated
/// Win32 Job Object (failing closed with zero uncontained fallback on
/// enclosing-Job or attribute-list errors).
///
/// # Host Preconditions
///
/// Callers using this helper directly must uphold the platform-specific
/// lifetime-wide host preconditions documented on
/// [`spawn_child_process`](crate::process::spawn_child_process) (Unix
/// `SIGCHLD`/exclusive-wait/non-`pipe2` invariants; Windows handle-inheritance
/// window and private Job-handle trust scope).
pub async fn run_build_command(
    command: &str,
    cwd: &Path,
    ambient_env: &BTreeMap<String, String>,
    build_timeout: Duration,
    shutdown_timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> BuildOutcome {
    #[cfg(unix)]
    {
        let spawned = crate::process::spawn_build_shell(
            command,
            cwd,
            ambient_env,
            shutdown_timeout,
        )
        .await;
        run_spawned_build(
            spawned,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        )
        .await
    }
    #[cfg(windows)]
    {
        let env_utf16: Vec<(Vec<u16>, Vec<u16>)> = ambient_env
            .iter()
            .map(|(k, v)| {
                (crate::cli::str_to_utf16(k), crate::cli::str_to_utf16(v))
            })
            .collect();
        let spawned = crate::process::spawn_build_shell(
            command,
            cwd,
            crate::process::WindowsEnvPlan::ExplicitUtf16(&env_utf16),
            shutdown_timeout,
        )
        .await;
        run_spawned_build(
            spawned,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        )
        .await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (
            command,
            cwd,
            ambient_env,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        );
        BuildOutcome {
            ran: true,
            exit_code: 1,
            timed_out: false,
            cancelled: false,
            output_tail: "build runner is only supported on Unix and Windows"
                .to_string(),
            teardown_unconfirmed_pgid: None,
            teardown_reason: None,
        }
    }
}

/// Runs `--build-with` on Windows inheriting the proxy's native ambient
/// environment unchanged (`lpEnvironment = NULL`) in its own private,
/// non-inheritable, atomically associated Job Object.
#[cfg(windows)]
pub async fn run_build_command_native_ambient(
    command: &str,
    cwd: &Path,
    build_timeout: Duration,
    shutdown_timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> BuildOutcome {
    let spawned = crate::process::spawn_build_shell(
        command,
        cwd,
        crate::process::WindowsEnvPlan::InheritAmbient,
        shutdown_timeout,
    )
    .await;
    run_spawned_build(spawned, build_timeout, shutdown_timeout, shutdown_rx)
        .await
}

#[cfg(any(unix, windows))]
async fn run_spawned_build<R>(
    spawned: crate::error::Result<(ManagedGroupHandle<SystemProcessOps>, R)>,
    build_timeout: Duration,
    shutdown_timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> BuildOutcome
where
    R: AsyncRead + Unpin,
{
    let (mut handle, mut output_pipe) = match spawned {
        Ok(pair) => pair,
        Err(crate::error::RevolverError::TeardownUnconfirmed {
            pgid,
            reason,
            ..
        }) => {
            return BuildOutcome {
                ran: true,
                exit_code: 124,
                timed_out: false,
                cancelled: false,
                output_tail: reason.clone(),
                teardown_unconfirmed_pgid: Some(pgid),
                teardown_reason: Some(reason),
            };
        },
        Err(err) => {
            return BuildOutcome {
                ran: true,
                exit_code: 1,
                timed_out: false,
                cancelled: false,
                output_tail: err.to_string(),
                teardown_unconfirmed_pgid: None,
                teardown_reason: None,
            };
        },
    };

    let mut ring = VecDeque::<u8>::with_capacity(BUILD_OUTPUT_TAIL_BYTES);
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + build_timeout;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut leader_exit: Option<i32> = None;
    let mut pipe_eof = false;

    loop {
        if *shutdown_rx.borrow() {
            cancelled = true;
            break;
        }
        if leader_exit.is_none() {
            match handle.poll_exit() {
                PollExitOutcome::Exited(code) => leader_exit = Some(code),
                PollExitOutcome::LostProof(_) => {
                    leader_exit = Some(1);
                    break;
                },
                PollExitOutcome::Running => {},
            }
        }
        if leader_exit.is_some() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        let remaining = deadline - now;
        let poll_step = remaining.min(Duration::from_millis(20));

        if pipe_eof {
            tokio::select! {
                _ = tokio::time::sleep(poll_step) => {},
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        cancelled = true;
                        break;
                    }
                }
            }
        } else {
            tokio::select! {
                read_res = output_pipe.read(&mut chunk) => {
                    match read_res {
                        Ok(0) | Err(_) => pipe_eof = true,
                        Ok(n) => push_bounded(&mut ring, &chunk[..n]),
                    }
                }
                _ = tokio::time::sleep(poll_step) => {}
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        cancelled = true;
                        break;
                    }
                }
            }
        }
    }

    // Always perform identity-anchored group teardown to sweep any lingering
    // in-group descendants (whether the build succeeded, failed, timed out,
    // or was cancelled).
    let teardown_outcome = handle.teardown(shutdown_timeout).await;

    // Drain any final bytes already in the pipe briefly after teardown.
    if !pipe_eof {
        let drain_deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < drain_deadline {
            match tokio::time::timeout(
                Duration::from_millis(10),
                output_pipe.read(&mut chunk),
            )
            .await
            {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => push_bounded(&mut ring, &chunk[..n]),
            }
        }
    }

    let output_tail = ring_to_utf8_tail(&ring);
    let (exit_code, teardown_unconfirmed_pgid, teardown_reason) =
        match teardown_outcome {
            TeardownOutcome::Confirmed { exit_code } => {
                let code = if timed_out || cancelled {
                    124
                } else {
                    leader_exit.or(exit_code).unwrap_or(1)
                };
                (code, None, None)
            },
            TeardownOutcome::Unconfirmed { pgid, reason } => {
                (124, Some(pgid), Some(reason))
            },
        };

    BuildOutcome {
        ran: true,
        exit_code,
        timed_out,
        cancelled,
        output_tail,
        teardown_unconfirmed_pgid,
        teardown_reason,
    }
}

fn push_bounded(ring: &mut VecDeque<u8>, bytes: &[u8]) {
    if bytes.len() >= BUILD_OUTPUT_TAIL_BYTES {
        ring.clear();
        ring.extend(&bytes[bytes.len() - BUILD_OUTPUT_TAIL_BYTES..]);
        return;
    }
    let overflow =
        (ring.len() + bytes.len()).saturating_sub(BUILD_OUTPUT_TAIL_BYTES);
    for _ in 0..overflow {
        ring.pop_front();
    }
    ring.extend(bytes);
}

fn ring_to_utf8_tail(ring: &VecDeque<u8>) -> String {
    let bytes: Vec<u8> = ring.iter().copied().collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
