//! Thin CLI binary entrypoint for `mcp-revolver`.

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use mcp_revolver::cli::{LogLevel, ProxyConfig, parse_cli_args};
use mcp_revolver::proxy::ProxySession;
use tokio::io::BufReader;
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

const STDERR_LOG_QUEUE_CAPACITY: usize = 256;

#[derive(Clone)]
struct LogSink {
    stderr_tx: SyncSender<Vec<u8>>,
    file: Option<Arc<Mutex<File>>>,
}

struct LogSinkWriter {
    buf: Vec<u8>,
    stderr_tx: SyncSender<Vec<u8>>,
    file: Option<Arc<Mutex<File>>>,
}

impl Write for LogSinkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogSinkWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        if let Some(file) = &self.file
            && let Ok(mut guard) = file.lock()
        {
            let _ = guard.write_all(&self.buf);
            let _ = guard.flush();
        }
        // Non-blocking try_send: backpressured or unread stderr must never
        // park signal delivery, coordinator teardown, or process exit.
        let bytes = std::mem::take(&mut self.buf);
        let _ = self.stderr_tx.try_send(bytes);
    }
}

impl<'a> MakeWriter<'a> for LogSink {
    type Writer = LogSinkWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogSinkWriter {
            buf: Vec::with_capacity(256),
            stderr_tx: self.stderr_tx.clone(),
            file: self.file.clone(),
        }
    }
}

fn init_tracing(
    level: LogLevel,
    log_file: Option<&Path>,
) -> io::Result<Option<Arc<Mutex<File>>>> {
    let file_handle = match log_file {
        Some(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let file =
                OpenOptions::new().create(true).append(true).open(path)?;
            Some(Arc::new(Mutex::new(file)))
        },
        None => None,
    };

    let (stderr_tx, stderr_rx) =
        mpsc::sync_channel::<Vec<u8>>(STDERR_LOG_QUEUE_CAPACITY);
    let _ = thread::Builder::new()
        .name("mcp-revolver-stderr-log".to_string())
        .spawn(move || {
            let mut stderr = io::stderr();
            while let Ok(chunk) = stderr_rx.recv() {
                if stderr.write_all(&chunk).is_err() {
                    break;
                }
                let _ = stderr.flush();
            }
        });

    let sink = LogSink {
        stderr_tx,
        file: file_handle.clone(),
    };
    let filter = EnvFilter::new(level.as_filter_str());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(sink)
        .with_ansi(false)
        .with_target(false)
        .init();
    Ok(file_handle)
}

#[cfg(unix)]
async fn recv_signal(opt: &mut Option<tokio::signal::unix::Signal>) {
    match opt {
        Some(s) => {
            let _ = s.recv().await;
        },
        None => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn recv_ctrl_c(opt: &mut Option<tokio::signal::windows::CtrlC>) {
    match opt {
        Some(s) => {
            let _ = s.recv().await;
        },
        None => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn recv_ctrl_break(opt: &mut Option<tokio::signal::windows::CtrlBreak>) {
    match opt {
        Some(s) => {
            let _ = s.recv().await;
        },
        None => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn recv_ctrl_close(opt: &mut Option<tokio::signal::windows::CtrlClose>) {
    match opt {
        Some(s) => {
            let _ = s.recv().await;
        },
        None => std::future::pending().await,
    }
}

#[cfg(windows)]
async fn recv_ctrl_shutdown(
    opt: &mut Option<tokio::signal::windows::CtrlShutdown>,
) {
    match opt {
        Some(s) => {
            let _ = s.recv().await;
        },
        None => std::future::pending().await,
    }
}

fn spawn_signal_listener(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        let signal_name: &str;
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            let mut sigint = signal(SignalKind::interrupt()).ok();
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sighup = signal(SignalKind::hangup()).ok();

            signal_name = tokio::select! {
                () = recv_signal(&mut sigint) => "SIGINT",
                () = recv_signal(&mut sigterm) => "SIGTERM",
                () = recv_signal(&mut sighup) => "SIGHUP",
            };
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{
                ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown,
            };

            let mut sig_c = ctrl_c().ok();
            let mut sig_break = ctrl_break().ok();
            let mut sig_close = ctrl_close().ok();
            let mut sig_shutdown = ctrl_shutdown().ok();

            signal_name = tokio::select! {
                () = recv_ctrl_c(&mut sig_c) => "Ctrl-C",
                () = recv_ctrl_break(&mut sig_break) => "Ctrl-Break",
                () = recv_ctrl_close(&mut sig_close) => "CTRL_CLOSE_EVENT",
                () = recv_ctrl_shutdown(&mut sig_shutdown) => {
                    "CTRL_SHUTDOWN_EVENT"
                }
            };
        }
        #[cfg(not(any(unix, windows)))]
        {
            if tokio::signal::ctrl_c().await.is_ok() {
                signal_name = "Ctrl-C";
            } else {
                return;
            }
        }
        // Notify shutdown BEFORE logging so diagnostics can never delay
        // cancellation or child teardown.
        let _ = shutdown_tx.send(true);
        info!(
            signal = signal_name,
            "received termination signal; shutting down"
        );
    });
}

fn main() -> ExitCode {
    let cli = match parse_cli_args(env::args_os()) {
        Ok(args) => args,
        Err(err) => err.exit(),
    };

    let config = match ProxyConfig::from_cli(cli) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("mcp-revolver: {err}");
            return ExitCode::from(2);
        },
    };

    #[cfg(unix)]
    if let Err(err) =
        mcp_revolver::process::install_default_sigchld_for_binary()
    {
        eprintln!("mcp-revolver: failed to configure SIGCHLD policy: {err}");
        return ExitCode::from(2);
    }

    let log_file_handle =
        match init_tracing(config.log_level, config.log_file.as_deref()) {
            Ok(handle) => handle,
            Err(err) => {
                eprintln!("mcp-revolver: failed to initialize logging: {err}");
                return ExitCode::from(2);
            },
        };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("mcp-revolver: failed to create async runtime: {err}");
            return ExitCode::from(1);
        },
    };

    let session = match ProxySession::from_process_env(config) {
        Ok(session) => session,
        Err(err) => {
            eprintln!("mcp-revolver: failed to capture environment: {err}");
            return ExitCode::from(2);
        },
    };
    let exit_code = runtime.block_on(async move {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        spawn_signal_listener(shutdown_tx);

        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        session.run(stdin, stdout, shutdown_rx).await
    });

    if exit_code.code() != 0 {
        warn!(
            code = exit_code.code(),
            "mcp-revolver exiting with non-zero status"
        );
    }
    if let Some(file) = log_file_handle
        && let Ok(mut guard) = file.lock()
    {
        let _ = guard.flush();
    }

    // Drop the runtime without waiting on orphan blocking stdio or stderr
    // forwarding threads when the caller keeps stdin open or leaves stderr /
    // stdout unread.
    runtime.shutdown_background();

    let byte = u8::try_from(exit_code.code().clamp(0, 255)).unwrap_or(1);
    ExitCode::from(byte)
}
