//! Native Windows unit tests exercising real Win32 Job Objects,
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` isolation, named-pipe peer-PID
//! verification, post-spawn fault rollback, abrupt future-drop Job-close
//! backstop, `--build-with` grandchild cleanup, and native UTF-16 ambient env
//! capture.

#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs;
use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use mcp_revolver::build::run_build_command;
use mcp_revolver::cli::{
    capture_native_windows_env, find_utf16_env_value, str_to_utf16,
};
use mcp_revolver::error::RevolverError;
use mcp_revolver::process::{
    TeardownOutcome, spawn_child_process, spawn_child_process_utf16,
    spawn_child_with_registrar, verify_named_pipe_peer_pid,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use windows_sys::Win32::Foundation::{
    GENERIC_READ, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

fn find_windows_python() -> PathBuf {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["python.exe", "python3.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file()
                    && fs::metadata(&candidate).is_ok_and(|m| m.len() > 0)
                {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("python.exe")
}

fn current_ambient_map() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            Some((k.into_string().ok()?, v.into_string().ok()?))
        })
        .collect()
}

fn open_process_sync(pid: u32) -> Option<OwnedHandle> {
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        None
    } else {
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}

async fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PID file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn wait_for_handle_exit(handle: &OwnedHandle, timeout_ms: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    let res =
        unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) };
    res == WAIT_OBJECT_0
}

#[test]
fn captures_native_utf16_windows_ambient_environment_cleanly() {
    let entries = capture_native_windows_env()
        .expect("GetEnvironmentStringsW capture must succeed");
    assert!(!entries.is_empty());
    assert!(
        find_utf16_env_value(&entries, "PATH").is_some()
            || find_utf16_env_value(&entries, "SystemRoot").is_some(),
        "native Windows ambient env should include PATH or SystemRoot"
    );
}

#[test]
fn named_pipe_peer_pid_verification_fails_closed_on_mismatch() {
    let self_pid = unsafe { GetCurrentProcessId() };
    let pipe_name: Vec<u16> =
        format!(r"\\.\pipe\mcp-revolver-peer-test-{self_pid}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

    let raw_server = unsafe {
        CreateNamedPipeW(
            pipe_name.as_ptr(),
            PIPE_ACCESS_OUTBOUND
                | FILE_FLAG_OVERLAPPED
                | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE
                | PIPE_READMODE_BYTE
                | PIPE_WAIT
                | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            null(),
        )
    };
    assert_ne!(raw_server, INVALID_HANDLE_VALUE);
    let server = unsafe { OwnedHandle::from_raw_handle(raw_server) };

    let raw_client = unsafe {
        CreateFileW(
            pipe_name.as_ptr(),
            GENERIC_READ,
            0,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    assert_ne!(raw_client, INVALID_HANDLE_VALUE);
    let _client = unsafe { OwnedHandle::from_raw_handle(raw_client) };

    assert!(verify_named_pipe_peer_pid(server.as_handle(), self_pid).is_ok());
    let mismatch = verify_named_pipe_peer_pid(
        server.as_handle(),
        self_pid.wrapping_add(4),
    )
    .expect_err("peer PID mismatch must fail closed");
    assert!(matches!(mismatch, RevolverError::ProcessSpawn(_)));
}

#[tokio::test]
async fn msvc_argv_roundtrips_through_real_windows_pe_executable() {
    let tmp = TempDir::new().expect("tempdir");
    let py = find_windows_python();
    let ambient = current_ambient_map();

    let script = tmp.path().join("echo_argv.py");
    fs::write(
        &script,
        "import json, sys\nprint(json.dumps(sys.argv[1:]))\n",
    )
    .expect("write script");

    let special_args = vec![
        script.display().to_string(),
        String::new(),
        "two words".to_string(),
        r#"quote"inside"#.to_string(),
        r#"trailing\slash\"#.to_string(),
        "& | %PATH% ^ > <".to_string(),
    ];

    let mut child = spawn_child_process(
        &py,
        &special_args,
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn python.exe");

    let mut stdout = child.stdout.take().expect("stdout");
    let mut output = String::new();
    stdout.read_to_string(&mut output).await.expect("read");
    let parsed: Vec<String> =
        serde_json::from_str(output.trim()).expect("valid json argv");
    assert_eq!(parsed, special_args[1..]);

    let outcome = child.teardown(Duration::from_secs(2)).await;
    assert!(matches!(outcome, TeardownOutcome::Confirmed { .. }));
}

#[tokio::test]
async fn concurrent_windows_launches_isolate_stdio_handles_via_handle_list() {
    let tmp = TempDir::new().expect("tempdir");
    let py = find_windows_python();
    let ambient = current_ambient_map();

    // Launch two long-lived siblings alongside a fast-exiting child.
    let mut sleeper_a = spawn_child_process(
        &py,
        &["-c".to_string(), "import time; time.sleep(30)".to_string()],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn sleeper_a");

    let mut fast = spawn_child_process(
        &py,
        &["-c".to_string(), "print('fast-done')".to_string()],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn fast");

    let mut sleeper_b = spawn_child_process(
        &py,
        &["-c".to_string(), "import time; time.sleep(30)".to_string()],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn sleeper_b");

    // Fast child's stdout MUST hit EOF promptly even while sleeper_a and
    // sleeper_b stay running (proving neither sibling inherited fast's pipe).
    let mut fast_stdout = fast.stdout.take().expect("fast stdout");
    let mut out = String::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        fast_stdout.read_to_string(&mut out),
    )
    .await
    .expect("fast stdout must reach EOF promptly without sibling pinning")
    .expect("read fast stdout");
    assert_eq!(out.trim(), "fast-done");

    assert!(matches!(
        fast.teardown(Duration::from_secs(2)).await,
        TeardownOutcome::Confirmed { .. }
    ));
    assert!(matches!(
        sleeper_a.teardown(Duration::from_secs(2)).await,
        TeardownOutcome::Confirmed { .. }
    ));
    assert!(matches!(
        sleeper_b.teardown(Duration::from_secs(2)).await,
        TeardownOutcome::Confirmed { .. }
    ));
}

#[tokio::test]
async fn post_create_registrar_fault_rolls_back_and_abrupt_drop_terminates_in_job_grandchild()
 {
    let tmp = TempDir::new().expect("tempdir");
    let py = find_windows_python();
    let ambient = current_ambient_map();

    // 1. Post-spawn registrar fault rolls back real Windows child cleanly.
    let pid_holder = std::sync::Arc::new(std::sync::Mutex::new(0u32));
    let pid_clone = std::sync::Arc::clone(&pid_holder);
    let err = spawn_child_with_registrar(
        &py,
        &["-c".to_string(), "import time; time.sleep(30)".to_string()],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
        move |pid, _i, _o, _e| {
            *pid_clone.lock().expect("pid lock") = pid as u32;
            Err("injected Windows IOCP registration fault".to_string())
        },
    )
    .await
    .err()
    .expect("fault registrar must fail");
    assert!(matches!(err, RevolverError::ProcessSpawn(_)));
    let rolled_back_pid = *pid_holder.lock().expect("pid lock");
    assert!(rolled_back_pid > 0);
    if let Some(proc_h) = open_process_sync(rolled_back_pid) {
        assert!(
            wait_for_handle_exit(&proc_h, 3000),
            "rolled-back child must exit cleanly"
        );
    }

    // 2. Abrupt handle drop triggers state-gated TerminateJobObject +
    // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE backstop; observe in-Job grandchild
    // exit independently from outside.
    let gc_pid_file = tmp.path().join("drop_gc.pid");
    let spawn_gc_py = format!(
        "import subprocess, sys, time; \
         p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); \
         open({:?}, 'w').write(str(p.pid)); \
         time.sleep(30)",
        gc_pid_file.display().to_string()
    );
    let child = spawn_child_process(
        &py,
        &["-c".to_string(), spawn_gc_py],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn child with grandchild");
    let gc_pid = wait_for_pid_file(&gc_pid_file, Duration::from_secs(5)).await;
    let gc_handle =
        open_process_sync(gc_pid).expect("open grandchild handle before drop");

    // Abruptly drop child without awaiting teardown().
    drop(child);

    assert!(
        wait_for_handle_exit(&gc_handle, 5000),
        "abrupt Drop must terminate in-Job grandchild via Job-close backstop"
    );
}

#[tokio::test]
async fn leader_exits_first_and_windows_build_with_grandchild_teardown_confirm_job_empty()
 {
    let tmp = TempDir::new().expect("tempdir");
    let py = find_windows_python();
    let ambient = current_ambient_map();

    // 1. Leader-exits-first child spawning a sleeping in-Job grandchild.
    let gc_pid_file = tmp.path().join("leader_first_gc.pid");
    let leader_py = format!(
        "import subprocess, sys; \
         p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], \
         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); \
         open({:?}, 'w').write(str(p.pid))",
        gc_pid_file.display().to_string()
    );
    let mut child = spawn_child_process(
        &py,
        &["-c".to_string(), leader_py],
        tmp.path(),
        &ambient,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn leader-exits-first");
    let gc_pid = wait_for_pid_file(&gc_pid_file, Duration::from_secs(5)).await;
    let gc_handle =
        open_process_sync(gc_pid).expect("open grandchild before teardown");

    let outcome = child.teardown(Duration::from_secs(2)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "expected Confirmed Job-empty teardown, got: {outcome:?}"
    );
    assert!(
        wait_for_handle_exit(&gc_handle, 3000),
        "in-Job grandchild must exit after leader-exits-first Job teardown"
    );

    // 2. --build-with spawning a background grandchild via pinned cmd.exe.
    let build_gc_file = tmp.path().join("build_gc.pid");
    let build_cmd = format!(
        "\"{}\" -c \"import subprocess, sys; \
         p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); \
         open(r'{}', 'w').write(str(p.pid))\"",
        py.display(),
        build_gc_file.display()
    );
    let (_tx, mut rx) = watch::channel(false);
    let res = run_build_command(
        &build_cmd,
        tmp.path(),
        &ambient,
        Duration::from_secs(10),
        Duration::from_secs(2),
        &mut rx,
    )
    .await;
    assert!(res.is_ok(), "build should succeed cleanly: {res:?}");
    let build_gc_pid =
        wait_for_pid_file(&build_gc_file, Duration::from_secs(3)).await;
    if let Some(h) = open_process_sync(build_gc_pid) {
        assert!(
            wait_for_handle_exit(&h, 3000),
            "build grandchild must be terminated by build Job teardown"
        );
    }
}

#[tokio::test]
async fn native_utf16_child_spawn_preserves_unicode_and_drive_entries() {
    let tmp = TempDir::new().expect("tempdir");
    let py = find_windows_python();

    let mut native = capture_native_windows_env().expect("capture native env");
    native.push((str_to_utf16("MCP_TEST_UNICØDE"), str_to_utf16("ok-val")));

    let mut child = spawn_child_process_utf16(
        &py,
        &[
            "-c".to_string(),
            "import os; print(os.environ.get('MCP_TEST_UNICØDE', ''))"
                .to_string(),
        ],
        tmp.path(),
        &native,
        Duration::from_secs(2),
    )
    .await
    .expect("spawn utf16 child");

    let mut stdout = child.stdout.take().expect("stdout");
    let mut out = String::new();
    stdout.read_to_string(&mut out).await.expect("read");
    assert_eq!(out.trim(), "ok-val");
    assert!(matches!(
        child.teardown(Duration::from_secs(2)).await,
        TeardownOutcome::Confirmed { .. }
    ));
}
