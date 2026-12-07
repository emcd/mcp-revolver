//! Async JSON-RPC 2.0 proxy coordinator (`ProxySession`), session state
//! machine, resource bounds, and runtime seam.

mod inventory;
mod io;
mod readiness;
mod relay;
mod restart;

use self::io::WriteOutcome;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

#[cfg(windows)]
use crate::build::run_build_command_native_ambient;
use crate::build::{BuildOutcome, run_build_command};
use crate::cli::ProxyConfig;
use crate::error::{Result, RevolverError};
#[cfg(windows)]
use crate::process::spawn_child_process_utf16;
use crate::process::{
    ChildProcess, PollExitOutcome, TeardownOutcome, spawn_child_process,
};
use crate::protocol::{
    BoundedLine, CHANNEL_CAPACITY, InternalIdAllocator, MAX_FRAME_BYTES,
    ParsedClientFrame, RequestIdKey, build_restart_tool, encode_frame,
    parse_client_frame, read_bounded_line,
};

/// Exit codes returned by [`ProxySession::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyExitCode(pub i32);

impl ProxyExitCode {
    /// Clean normal termination.
    pub const OK: Self = Self(0);
    /// Non-zero failure (for example an oversized upstream stdin frame).
    pub const ERROR: Self = Self(1);
    /// Terminal unconfirmed teardown or stalled upstream stdout drain.
    pub const UNCONFIRMED_OR_STALLED: Self = Self(124);

    /// Returns the numeric process exit code.
    #[must_use]
    pub const fn code(self) -> i32 {
        self.0
    }
}

/// Boxed `Send` future alias used by [`ProxyRuntime`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runtime seam abstracting child spawning, teardown, and `--build-with`
/// execution so production runs real OS processes while integration tests can
/// deterministically exercise unconfirmed teardown latches.
pub trait ProxyRuntime: Send + Sync {
    /// Spawns a child server process using the pinned executable path, using
    /// `teardown_timeout` if post-spawn stream setup fails after `execve`.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::ProcessSpawn`] if launch or stream setup fails
    /// with confirmed cleanup, or [`RevolverError::TeardownUnconfirmed`] if
    /// post-spawn cleanup cannot be confirmed.
    fn spawn_child<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env: &'a BTreeMap<String, String>,
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>>;

    /// Executes bounded identity-anchored teardown of a child process.
    fn teardown_child<'a>(
        &'a self,
        child: &'a mut ChildProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, TeardownOutcome>;

    /// Spawns a child process on Windows directly from native UTF-16
    /// `(name, value)` environment entries without UTF-8 conversion.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::ProcessSpawn`] if launch or stream setup fails
    /// with confirmed cleanup, or [`RevolverError::TeardownUnconfirmed`] if
    /// post-spawn cleanup cannot be confirmed.
    #[cfg(windows)]
    fn spawn_child_utf16<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env_utf16: &'a [(Vec<u16>, Vec<u16>)],
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        let fallback: BTreeMap<String, String> = env_utf16
            .iter()
            .map(|(k, v)| {
                (String::from_utf16_lossy(k), String::from_utf16_lossy(v))
            })
            .collect();
        Box::pin(async move {
            self.spawn_child(
                executable,
                args,
                cwd,
                &fallback,
                teardown_timeout,
            )
            .await
        })
    }

    /// Executes `--build-with` under `build_timeout` and `shutdown_timeout`.
    fn run_build<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        ambient_env: &'a BTreeMap<String, String>,
        build_timeout: Duration,
        shutdown_timeout: Duration,
        shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome>;

    /// Executes `--build-with` on Windows inheriting the proxy's native
    /// ambient environment unchanged (`lpEnvironment = NULL`).
    #[cfg(windows)]
    fn run_build_native<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        ambient_env: &'a BTreeMap<String, String>,
        build_timeout: Duration,
        shutdown_timeout: Duration,
        shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome> {
        self.run_build(
            command,
            cwd,
            ambient_env,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        )
    }
}

/// Default production [`ProxyRuntime`] delegating directly to OS process
/// spawning, identity-anchored teardown, and the `--build-with` runner.
#[derive(Debug, Default)]
pub struct SystemProxyRuntime;

impl ProxyRuntime for SystemProxyRuntime {
    fn spawn_child<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env: &'a BTreeMap<String, String>,
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        Box::pin(spawn_child_process(
            executable,
            args,
            cwd,
            env,
            teardown_timeout,
        ))
    }

    #[cfg(windows)]
    fn spawn_child_utf16<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env_utf16: &'a [(Vec<u16>, Vec<u16>)],
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        Box::pin(spawn_child_process_utf16(
            executable,
            args,
            cwd,
            env_utf16,
            teardown_timeout,
        ))
    }

    fn teardown_child<'a>(
        &'a self,
        child: &'a mut ChildProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, TeardownOutcome> {
        Box::pin(child.teardown(timeout))
    }

    fn run_build<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        ambient_env: &'a BTreeMap<String, String>,
        build_timeout: Duration,
        shutdown_timeout: Duration,
        shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome> {
        Box::pin(run_build_command(
            command,
            cwd,
            ambient_env,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        ))
    }

    #[cfg(windows)]
    fn run_build_native<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        _ambient_env: &'a BTreeMap<String, String>,
        build_timeout: Duration,
        shutdown_timeout: Duration,
        shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome> {
        Box::pin(run_build_command_native_ambient(
            command,
            cwd,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        ))
    }
}

/// Async restartable stdio MCP proxy session parameterized over generic
/// `AsyncBufRead` and `AsyncWrite` streams.
///
/// # Host Preconditions
///
/// When backed by [`SystemProxyRuntime`], embedding hosts must uphold the
/// lifetime-wide platform preconditions documented on [`spawn_child_process`]:
/// - **Unix:** preserve `SIGCHLD` as `SIG_DFL` without `SA_NOCLDWAIT` for the
///   entire lifetime of managed child and build leaders, run no competing
///   waiter (`waitpid(-1)` or custom `SIGCHLD` reaper), and avoid concurrent
///   unrelated process creation that can inherit descriptors while spawning on
///   targets without atomic `pipe2(O_CLOEXEC)`.
/// - **Windows:** avoid concurrent unrelated `CreateProcessW(...,
///   bInheritHandles = TRUE)` calls without an attribute list during spawns;
///   treat private Job-handle kill-on-close as lifecycle management for
///   Job-contained members (not a same-user security sandbox), and note that
///   cooperative shutdown via `shutdown_rx` drives bounded teardown to a
///   deterministic exit code whereas abrupt future drop engages the
///   asynchronous Job-close backstop without a confirmation verdict.
pub struct ProxySession<R: ProxyRuntime = SystemProxyRuntime> {
    config: ProxyConfig,
    ambient_env: BTreeMap<String, String>,
    #[cfg(windows)]
    native_windows_ambient: Option<Vec<(Vec<u16>, Vec<u16>)>>,
    runtime: Arc<R>,
}

impl ProxySession<SystemProxyRuntime> {
    /// Constructs a production [`ProxySession`] backed by
    /// [`SystemProxyRuntime`].
    #[must_use]
    pub fn new(
        config: ProxyConfig,
        ambient_env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            config,
            ambient_env,
            #[cfg(windows)]
            native_windows_ambient: None,
            runtime: Arc::new(SystemProxyRuntime),
        }
    }

    /// Constructs a production [`ProxySession`] capturing the current
    /// process's native ambient environment.
    ///
    /// On Windows, captures the native ordered UTF-16 block via
    /// `GetEnvironmentStringsW` without UTF-8 conversion or panicking on
    /// unpaired surrogates, preserving `=X:` drive-cwd entries for children
    /// and running `--build-with` with the inherited native ambient
    /// environment unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::InvalidConfig`] on Windows if
    /// `GetEnvironmentStringsW` fails.
    pub fn from_process_env(config: ProxyConfig) -> Result<Self> {
        #[cfg(windows)]
        {
            let native = crate::cli::capture_native_windows_env()?;
            Ok(Self {
                config,
                ambient_env: BTreeMap::new(),
                native_windows_ambient: Some(native),
                runtime: Arc::new(SystemProxyRuntime),
            })
        }
        #[cfg(not(windows))]
        {
            let ambient_env: BTreeMap<String, String> =
                std::env::vars().collect();
            Ok(Self::new(config, ambient_env))
        }
    }

    /// Constructs a production Windows [`ProxySession`] backed by an explicit
    /// native UTF-16 ambient environment entry list.
    #[cfg(windows)]
    #[must_use]
    pub fn with_native_windows_env(
        config: ProxyConfig,
        native_env: Vec<(Vec<u16>, Vec<u16>)>,
    ) -> Self {
        Self {
            config,
            ambient_env: BTreeMap::new(),
            native_windows_ambient: Some(native_env),
            runtime: Arc::new(SystemProxyRuntime),
        }
    }
}

impl<R: ProxyRuntime + 'static> ProxySession<R> {
    /// Constructs a [`ProxySession`] with an explicit [`ProxyRuntime`] seam.
    #[must_use]
    pub fn with_runtime(
        config: ProxyConfig,
        ambient_env: BTreeMap<String, String>,
        runtime: Arc<R>,
    ) -> Self {
        Self {
            config,
            ambient_env,
            #[cfg(windows)]
            native_windows_ambient: None,
            runtime,
        }
    }

    /// Runs the proxy coordinator loop over `stdin` and `stdout` until
    /// upstream EOF, broken pipe, oversized upstream frame, or `shutdown_rx`
    /// becomes `true`.
    ///
    /// When using [`SystemProxyRuntime`] on Unix, callers must maintain the
    /// lifetime-wide `SIGCHLD` (`SIG_DFL`, no `SA_NOCLDWAIT`), exclusive-wait,
    /// and `fork`/descriptor host preconditions documented on
    /// [`ProxySession`] and [`spawn_child_process`].
    pub async fn run<I, O>(
        self,
        stdin: I,
        stdout: O,
        shutdown_rx: watch::Receiver<bool>,
    ) -> ProxyExitCode
    where
        I: AsyncBufRead + Unpin + Send + 'static,
        O: AsyncWrite + Unpin + Send + 'static,
    {
        let (client_tx, client_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (outbound_tx, outbound_rx) = mpsc::channel(CHANNEL_CAPACITY);

        let reader_handle = spawn_upstream_reader(stdin, client_tx);
        let mut writer_handle = spawn_upstream_writer(stdout, outbound_rx);

        let mut coord = ProxyCoordinator {
            config: self.config,
            ambient_env: self.ambient_env,
            #[cfg(windows)]
            native_windows_ambient: self.native_windows_ambient,
            runtime: self.runtime,
            outbound_tx,
            client_rx,
            deferred_client: VecDeque::new(),
            shutdown_rx,
            internal_ids: InternalIdAllocator::new(),
            pending_client: HashMap::new(),
            child: None,
            handshake: HandshakeState::default(),
            tool_inventory_epoch: 0,
            reservation: ToolReservation::Unverified,
            last_verified_tools: None,
            restart_in_progress: false,
            child_unconfirmed: None,
            build_unconfirmed: None,
            upstream_eof: false,
            upstream_oversized: false,
            stdout_broken: false,
            stdout_stalled: false,
            outbound_deadline_override: None,
        };

        coord.run_loop().await;
        coord.shutdown_cleanup().await;

        let unconfirmed = coord.has_any_unconfirmed();
        let oversized = coord.upstream_oversized;
        let stdout_stalled = coord.stdout_stalled;
        let shutdown_timeout = coord.config.shutdown_timeout;
        drop(coord.outbound_tx);
        reader_handle.abort();

        let drain_stalled = if stdout_stalled {
            writer_handle.abort();
            true
        } else {
            match tokio::time::timeout(shutdown_timeout, &mut writer_handle)
                .await
            {
                Ok(Ok(StdoutExit::Clean | StdoutExit::BrokenPipe))
                | Ok(Err(_)) => false,
                Err(_) => {
                    writer_handle.abort();
                    error!(
                        timeout_ms = shutdown_timeout.as_millis(),
                        "upstream stdout drain stalled past shutdown timeout"
                    );
                    true
                },
            }
        };

        if unconfirmed || drain_stalled {
            ProxyExitCode::UNCONFIRMED_OR_STALLED
        } else if oversized {
            ProxyExitCode::ERROR
        } else {
            ProxyExitCode::OK
        }
    }
}

pub(super) enum ClientInput {
    Frame(ParsedClientFrame),
    InvalidJson(String),
    Oversized,
    Eof,
}

pub(super) enum ChildStdoutEvent {
    Line(String),
    Oversized,
    Eof,
    IoError(String),
}

enum StdoutExit {
    Clean,
    BrokenPipe,
}

#[derive(Debug, Clone)]
pub(super) struct UnconfirmedRecord {
    pub(super) pgid: i32,
    pub(super) source_kind: &'static str,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum SessionProtocol {
    #[default]
    Unknown,
    Stateless,
    Stateful,
}

#[derive(Debug, Clone, Default)]
pub(super) struct HandshakeState {
    pub(super) protocol: SessionProtocol,
    pub(super) initialize_params: Option<Value>,
    pub(super) negotiated_protocol_version: Option<String>,
    pub(super) initialized_notification: bool,
    pub(super) discover_request: Option<Value>,
    pub(super) initial_supported_versions: Option<BTreeSet<String>>,
    pub(super) preferred_stateless_version: Option<String>,
    pub(super) confirmed_stateless_version: Option<String>,
    pub(super) advertised_capabilities: Option<Value>,
    pub(super) child_advertised_tools: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolReservation {
    Unverified,
    Reserved { child_tools: BTreeSet<String> },
    Collision { tool_name: String },
}

#[derive(Debug, Clone)]
pub(super) enum PendingClientKind {
    Discover { raw_request: Value },
    Initialize,
    ToolsList { has_cursor: bool },
    Passthrough,
}

#[derive(Debug, Clone)]
pub(super) struct PendingClientEntry {
    pub(super) id: Value,
    pub(super) kind: PendingClientKind,
    pub(super) stateless_version: Option<String>,
}

pub(super) struct ActiveChild {
    pub(super) process: ChildProcess,
    pub(super) stdout_rx: mpsc::Receiver<ChildStdoutEvent>,
    pub(super) stdout_task: JoinHandle<()>,
    pub(super) stdout_eof: bool,
}

impl ActiveChild {
    pub(super) fn from_process(mut process: ChildProcess) -> Self {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let stdout = process.stdout.take();
        let stdout_task = tokio::spawn(async move {
            let Some(mut reader) = stdout else {
                let _ = tx.send(ChildStdoutEvent::Eof).await;
                return;
            };
            loop {
                match read_bounded_line(&mut reader, MAX_FRAME_BYTES).await {
                    Ok(BoundedLine::Eof) => {
                        let _ = tx.send(ChildStdoutEvent::Eof).await;
                        break;
                    },
                    Ok(BoundedLine::Oversized) => {
                        let _ = tx.send(ChildStdoutEvent::Oversized).await;
                        break;
                    },
                    Ok(BoundedLine::Line(line)) => {
                        if tx.send(ChildStdoutEvent::Line(line)).await.is_err()
                        {
                            break;
                        }
                    },
                    Err(err) => {
                        let _ = tx
                            .send(ChildStdoutEvent::IoError(err.to_string()))
                            .await;
                        break;
                    },
                }
            }
        });
        Self {
            process,
            stdout_rx: rx,
            stdout_task,
            stdout_eof: false,
        }
    }
}

pub(super) struct ProxyCoordinator<R: ProxyRuntime> {
    pub(super) config: ProxyConfig,
    pub(super) ambient_env: BTreeMap<String, String>,
    #[cfg(windows)]
    pub(super) native_windows_ambient: Option<Vec<(Vec<u16>, Vec<u16>)>>,
    pub(super) runtime: Arc<R>,
    pub(super) outbound_tx: mpsc::Sender<Vec<u8>>,
    pub(super) client_rx: mpsc::Receiver<ClientInput>,
    pub(super) deferred_client: VecDeque<ClientInput>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
    pub(super) internal_ids: InternalIdAllocator,
    pub(super) pending_client: HashMap<RequestIdKey, PendingClientEntry>,
    pub(super) child: Option<ActiveChild>,
    pub(super) handshake: HandshakeState,
    pub(super) tool_inventory_epoch: u64,
    pub(super) reservation: ToolReservation,
    pub(super) last_verified_tools: Option<BTreeSet<String>>,
    pub(super) restart_in_progress: bool,
    pub(super) child_unconfirmed: Option<UnconfirmedRecord>,
    pub(super) build_unconfirmed: Option<UnconfirmedRecord>,
    pub(super) upstream_eof: bool,
    pub(super) upstream_oversized: bool,
    pub(super) stdout_broken: bool,
    pub(super) stdout_stalled: bool,
    pub(super) outbound_deadline_override: Option<Instant>,
}

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    pub(super) fn has_live_child(&self) -> bool {
        self.child.is_some()
    }

    pub(super) fn has_any_unconfirmed(&self) -> bool {
        self.child_unconfirmed.is_some() || self.build_unconfirmed.is_some()
    }

    pub(super) fn active_unconfirmed(&self) -> Option<&UnconfirmedRecord> {
        self.child_unconfirmed
            .as_ref()
            .or(self.build_unconfirmed.as_ref())
    }

    pub(super) fn should_stop(&self) -> bool {
        self.upstream_eof
            || self.upstream_oversized
            || self.stdout_broken
            || self.stdout_stalled
            || *self.shutdown_rx.borrow()
    }

    pub(super) fn active_client_id_set(&self) -> HashSet<RequestIdKey> {
        self.pending_client.keys().cloned().collect()
    }

    pub(super) fn restart_tool_descriptor(&self) -> Value {
        build_restart_tool(
            &self.config.tool_name,
            self.config.arguments_policy.is_enabled(),
            self.config.environment_policy.is_enabled(),
            self.config.directory_policy.is_enabled(),
            &self.config.raw_command,
        )
    }

    pub(super) async fn send_upstream(&mut self, value: &Value) -> bool {
        if self.stdout_broken
            || self.stdout_stalled
            || *self.shutdown_rx.borrow()
        {
            return false;
        }
        let encoded = match encode_frame(value) {
            Ok(bytes) => bytes,
            Err(err) => {
                error!(%err, "failed to encode outbound JSON-RPC frame");
                return false;
            },
        };
        let bytes = match self.outbound_tx.try_send(encoded) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.stdout_broken = true;
                return false;
            },
            Err(mpsc::error::TrySendError::Full(bytes)) => bytes,
        };
        let deadline = self
            .outbound_deadline_override
            .unwrap_or_else(|| Instant::now() + self.config.shutdown_timeout);
        if Instant::now() >= deadline {
            warn!("upstream stdout queue stalled past deadline");
            self.stdout_stalled = true;
            return false;
        }
        let sleep_until = tokio::time::Instant::from_std(deadline);
        loop {
            tokio::select! {
                biased;
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        self.stdout_stalled = true;
                        return false;
                    }
                }
                _ = tokio::time::sleep_until(sleep_until) => {
                    warn!("upstream stdout queue stalled past deadline");
                    self.stdout_stalled = true;
                    return false;
                }
                res = self.outbound_tx.reserve() => {
                    match res {
                        Ok(permit) => {
                            permit.send(bytes);
                            return true;
                        },
                        Err(_) => {
                            self.stdout_broken = true;
                            return false;
                        },
                    }
                }
            }
        }
    }

    pub(super) async fn spawn_initial_child(&mut self) {
        #[cfg(windows)]
        let spawn_result = if let Some(ref native_env) =
            self.native_windows_ambient
        {
            let env_utf16 = match self
                .config
                .resolve_windows_environment_utf16(native_env, None)
            {
                Ok(env) => env,
                Err(err) => {
                    error!(%err, "failed to resolve initial child environment");
                    return;
                },
            };
            self.runtime
                .spawn_child_utf16(
                    &self.config.resolved_command,
                    &self.config.default_args,
                    &self.config.cwd,
                    &env_utf16,
                    self.config.shutdown_timeout,
                )
                .await
        } else {
            let env =
                match self.config.resolve_environment(&self.ambient_env, None)
                {
                    Ok(env) => env,
                    Err(err) => {
                        error!(
                            %err,
                            "failed to resolve initial child environment"
                        );
                        return;
                    },
                };
            self.runtime
                .spawn_child(
                    &self.config.resolved_command,
                    &self.config.default_args,
                    &self.config.cwd,
                    &env,
                    self.config.shutdown_timeout,
                )
                .await
        };
        #[cfg(not(windows))]
        let spawn_result = {
            let env =
                match self.config.resolve_environment(&self.ambient_env, None)
                {
                    Ok(env) => env,
                    Err(err) => {
                        error!(
                            %err,
                            "failed to resolve initial child environment"
                        );
                        return;
                    },
                };
            self.runtime
                .spawn_child(
                    &self.config.resolved_command,
                    &self.config.default_args,
                    &self.config.cwd,
                    &env,
                    self.config.shutdown_timeout,
                )
                .await
        };
        match spawn_result {
            Ok(process) => {
                info!(
                    pid = process.pid(),
                    command = %self.config.resolved_command.display(),
                    "spawned initial child MCP server"
                );
                self.tool_inventory_epoch =
                    self.tool_inventory_epoch.wrapping_add(1);
                self.reservation = ToolReservation::Unverified;
                self.child = Some(ActiveChild::from_process(process));
            },
            Err(RevolverError::TeardownUnconfirmed {
                pgid,
                source_kind,
                reason,
            }) => {
                error!(
                    pgid,
                    source = source_kind,
                    %reason,
                    "initial child post-spawn setup failed with unconfirmed \
                     teardown; latching terminal TeardownUnconfirmed"
                );
                self.child_unconfirmed = Some(UnconfirmedRecord {
                    pgid,
                    source_kind,
                    reason,
                });
                self.child = None;
            },
            Err(err) => {
                error!(
                    %err,
                    "initial child spawn failed; proxy staying alive in \
                     Stopped state"
                );
                self.child = None;
            },
        }
    }

    async fn run_loop(&mut self) {
        self.spawn_initial_child().await;
        let mut exit_poll = tokio::time::interval(Duration::from_millis(25));
        exit_poll
            .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while !self.should_stop() {
            if let Some(input) = self.deferred_client.pop_front() {
                self.handle_client_input(input).await;
                continue;
            }

            if self.child.is_some() {
                let mut child_event: Option<ChildStdoutEvent> = None;
                let mut client_event: Option<ClientInput> = None;
                let mut poll_tick = false;

                {
                    let child = self.child.as_mut().expect("checked is_some");
                    tokio::select! {
                        biased;
                        changed = self.shutdown_rx.changed() => {
                            if changed.is_err() || *self.shutdown_rx.borrow() {
                                break;
                            }
                        }
                        ev = child.stdout_rx.recv(), if !child.stdout_eof => {
                            child_event = Some(ev.unwrap_or(ChildStdoutEvent::Eof));
                        }
                        inp = self.client_rx.recv() => {
                            client_event = Some(inp.unwrap_or(ClientInput::Eof));
                        }
                        _ = exit_poll.tick() => {
                            poll_tick = true;
                        }
                    }
                }

                if let Some(ev) = child_event {
                    self.handle_live_child_event(ev).await;
                } else if let Some(inp) = client_event {
                    self.handle_client_input(inp).await;
                } else if poll_tick {
                    self.check_live_child_exit().await;
                }
            } else {
                tokio::select! {
                    biased;
                    changed = self.shutdown_rx.changed() => {
                        if changed.is_err() || *self.shutdown_rx.borrow() {
                            break;
                        }
                    }
                    inp = self.client_rx.recv() => {
                        let input = inp.unwrap_or(ClientInput::Eof);
                        self.handle_client_input(input).await;
                    }
                }
            }
        }
    }

    async fn check_live_child_exit(&mut self) {
        let exited = match self.child.as_mut() {
            Some(child) => match child.process.handle.poll_exit() {
                PollExitOutcome::Running => false,
                PollExitOutcome::Exited(_) | PollExitOutcome::LostProof(_) => {
                    true
                },
            },
            None => false,
        };
        if exited {
            self.handle_unexpected_child_exit(false).await;
        }
    }

    async fn shutdown_cleanup(&mut self) {
        if let Some(mut active) = self.child.take() {
            let outcome = self
                .runtime
                .teardown_child(
                    &mut active.process,
                    self.config.shutdown_timeout,
                )
                .await;
            active.stdout_task.abort();
            if let TeardownOutcome::Unconfirmed { pgid, reason } = outcome {
                self.child_unconfirmed = Some(UnconfirmedRecord {
                    pgid,
                    source_kind: "child",
                    reason,
                });
            }
        }
    }
}

pub(super) fn raw_capabilities_has_tools(response: &Value) -> bool {
    response
        .get("result")
        .and_then(|r| r.get("capabilities"))
        .and_then(|c| c.get("tools"))
        .is_some_and(|t| !t.is_null() && *t != Value::Bool(false))
}

fn spawn_upstream_reader<I>(
    mut stdin: I,
    tx: mpsc::Sender<ClientInput>,
) -> JoinHandle<()>
where
    I: AsyncBufRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match read_bounded_line(&mut stdin, MAX_FRAME_BYTES).await {
                Ok(BoundedLine::Eof) => {
                    let _ = tx.send(ClientInput::Eof).await;
                    break;
                },
                Ok(BoundedLine::Oversized) => {
                    let _ = tx.send(ClientInput::Oversized).await;
                    break;
                },
                Ok(BoundedLine::Line(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let msg = match parse_client_frame(&line) {
                        Ok(parsed) => ClientInput::Frame(parsed),
                        Err(err) => ClientInput::InvalidJson(err.to_string()),
                    };
                    if tx.send(msg).await.is_err() {
                        break;
                    }
                },
                Err(err) => {
                    debug!(%err, "upstream stdin read ended with error");
                    let _ = tx.send(ClientInput::Eof).await;
                    break;
                },
            }
        }
    })
}

fn spawn_upstream_writer<O>(
    mut stdout: O,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> JoinHandle<StdoutExit>
where
    O: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if stdout.write_all(&frame).await.is_err() {
                return StdoutExit::BrokenPipe;
            }
            if stdout.flush().await.is_err() {
                return StdoutExit::BrokenPipe;
            }
        }
        StdoutExit::Clean
    })
}
