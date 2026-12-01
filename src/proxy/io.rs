//! Interruptible, deadline-bounded child `stdin` frame writes.

use std::time::Instant;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use super::{ActiveChild, ClientInput, ProxyCoordinator, ProxyRuntime};
use crate::error::RevolverError;
use crate::protocol::{CHANNEL_CAPACITY, encode_frame};

/// Outcome of an interruptible, deadline-bounded write to child `stdin`.
pub(super) enum WriteOutcome {
    /// Complete JSON-RPC line written and flushed.
    Ok,
    /// Interrupted by proxy shutdown, upstream EOF, or oversized upstream input.
    Shutdown,
    /// Child `stdin` remained blocked past the configured deadline.
    TimedOut,
    /// Encoding error or broken child `stdin` pipe.
    Broken(RevolverError),
}

impl ActiveChild {
    /// Writes and flushes one JSON-RPC frame to child `stdin`, remaining
    /// interruptible by `shutdown_rx` and bounded by `deadline`.
    pub(super) async fn write_frame_until(
        &mut self,
        value: &Value,
        deadline: Instant,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) -> WriteOutcome {
        let encoded = match encode_frame(value) {
            Ok(bytes) => bytes,
            Err(err) => return WriteOutcome::Broken(err),
        };
        let Some(stdin) = self.process.stdin.as_mut() else {
            return WriteOutcome::Broken(RevolverError::Protocol(
                "child stdin is closed".to_string(),
            ));
        };
        let mut written = 0usize;
        while written < encoded.len() {
            if *shutdown_rx.borrow() {
                return WriteOutcome::Shutdown;
            }
            if Instant::now() >= deadline {
                return WriteOutcome::TimedOut;
            }
            let sleep_until = tokio::time::Instant::from_std(deadline);
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return WriteOutcome::Shutdown;
                    }
                }
                _ = tokio::time::sleep_until(sleep_until) => {
                    return WriteOutcome::TimedOut;
                }
                res = stdin.write(&encoded[written..]) => {
                    match res {
                        Ok(0) => {
                            return WriteOutcome::Broken(
                                RevolverError::Protocol(
                                    "child stdin closed mid-write".to_string(),
                                ),
                            );
                        },
                        Ok(n) => written += n,
                        Err(err) => {
                            return WriteOutcome::Broken(RevolverError::Io(err));
                        },
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return WriteOutcome::TimedOut;
        }
        let sleep_until = tokio::time::Instant::from_std(deadline);
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return WriteOutcome::Shutdown;
                }
            }
            _ = tokio::time::sleep_until(sleep_until) => {
                return WriteOutcome::TimedOut;
            }
            res = stdin.flush() => {
                if let Err(err) = res {
                    return WriteOutcome::Broken(RevolverError::Io(err));
                }
            }
        }
        WriteOutcome::Ok
    }
}

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    /// Writes and flushes one JSON-RPC frame to the currently live child
    /// `stdin`, remaining immediately interruptible by `shutdown_rx` and
    /// bounded by `deadline`.
    ///
    /// When `deferred_client` has spare capacity, upstream EOF or oversized
    /// markers arriving on `client_rx` also interrupt the write; once
    /// `deferred_client` reaches `CHANNEL_CAPACITY`, `client_rx` applies
    /// backpressure so queued upstream EOF/oversize markers wait behind
    /// already-queued frames rather than spuriously rejecting bursts.
    pub(super) async fn write_live_child_frame(
        &mut self,
        value: &Value,
        deadline: Instant,
    ) -> WriteOutcome {
        let encoded = match encode_frame(value) {
            Ok(bytes) => bytes,
            Err(err) => return WriteOutcome::Broken(err),
        };
        let mut written = 0usize;
        while written < encoded.len() {
            if self.should_stop() {
                return WriteOutcome::Shutdown;
            }
            if Instant::now() >= deadline {
                return WriteOutcome::TimedOut;
            }
            let sleep_until = tokio::time::Instant::from_std(deadline);
            let mut client_ev: Option<ClientInput> = None;
            let mut write_res: Option<std::io::Result<usize>> = None;
            let mut timed_out = false;
            {
                let Some(child) = self.child.as_mut() else {
                    return WriteOutcome::Broken(RevolverError::Protocol(
                        "no live child".to_string(),
                    ));
                };
                let Some(stdin) = child.process.stdin.as_mut() else {
                    return WriteOutcome::Broken(RevolverError::Protocol(
                        "child stdin is closed".to_string(),
                    ));
                };
                tokio::select! {
                    biased;
                    changed = self.shutdown_rx.changed() => {
                        if changed.is_err() || *self.shutdown_rx.borrow() {
                            return WriteOutcome::Shutdown;
                        }
                    }
                    _ = tokio::time::sleep_until(sleep_until) => {
                        timed_out = true;
                    }
                    res = stdin.write(&encoded[written..]) => {
                        write_res = Some(res);
                    }
                    inp = self.client_rx.recv(),
                        if self.deferred_client.len() < CHANNEL_CAPACITY =>
                    {
                        client_ev = Some(inp.unwrap_or(ClientInput::Eof));
                    }
                }
            }
            if timed_out {
                return WriteOutcome::TimedOut;
            }
            if let Some(inp) = client_ev {
                if self.pump_client_during_wait(inp).await {
                    return WriteOutcome::Shutdown;
                }
                continue;
            }
            if let Some(res) = write_res {
                match res {
                    Ok(0) => {
                        return WriteOutcome::Broken(RevolverError::Protocol(
                            "child stdin closed mid-write".to_string(),
                        ));
                    },
                    Ok(n) => written += n,
                    Err(err) => {
                        return WriteOutcome::Broken(RevolverError::Io(err));
                    },
                }
            }
        }
        if Instant::now() >= deadline {
            return WriteOutcome::TimedOut;
        }
        let sleep_until = tokio::time::Instant::from_std(deadline);
        let Some(child) = self.child.as_mut() else {
            return WriteOutcome::Broken(RevolverError::Protocol(
                "no live child".to_string(),
            ));
        };
        let Some(stdin) = child.process.stdin.as_mut() else {
            return WriteOutcome::Broken(RevolverError::Protocol(
                "child stdin is closed".to_string(),
            ));
        };
        tokio::select! {
            biased;
            changed = self.shutdown_rx.changed() => {
                if changed.is_err() || *self.shutdown_rx.borrow() {
                    return WriteOutcome::Shutdown;
                }
            }
            _ = tokio::time::sleep_until(sleep_until) => {
                return WriteOutcome::TimedOut;
            }
            res = stdin.flush() => {
                if let Err(err) = res {
                    return WriteOutcome::Broken(RevolverError::Io(err));
                }
            }
        }
        WriteOutcome::Ok
    }
}
