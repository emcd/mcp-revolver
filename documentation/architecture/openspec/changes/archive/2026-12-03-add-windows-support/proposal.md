## Why

`mcp-revolver` 0.1 supports Linux and macOS only, failing closed on Windows
for both child spawning and runtime argument/environment overrides. Developers
running MCP servers on Windows (Claude Code, Cursor, VS Code, Antigravity)
need the same restartable stdio proxy with leak-free grandchild teardown,
pre-restart builds, and startup executable pinning.

## What Changes

- Add a native Windows process supervision backend under `src/process/` using
  private, non-inheritable Win32 Job Objects
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, no breakaway flags, never duplicated
  or exposed to children/callers), atomic Job association at process creation
  via `STARTUPINFOEXW` `PROC_THREAD_ATTRIBUTE_JOB_LIST` paired with stdio-only
  `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (failing closed with a typed launch
  refusal on incompatible enclosing Jobs or attribute-list errors with zero
  uncontained/resumed fallback), immediate RAII ownership on creation with
  bounded rollback on resume/setup failure (cooperatively driven to a terminal
  `Confirmed`/`TeardownUnconfirmed` outcome in the coordinator, distinct from
  the state-gated `Drop` termination + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
  backstop on abrupt caller future drop), handle-only teardown (`stdin` close +
  bounded wait + `TerminateJobObject` — zero outbound numeric
  `GenerateConsoleCtrlEvent`), and bounded zero-active Job confirmation
  (`ActiveProcesses == 0` via `QueryInformationJobObject`) within the teardown
  budget without extra termination calls.
- Use IOCP-native Windows named pipes (`CreateNamedPipeW` +
  `tokio::net::windows::named_pipe`, `FILE_FLAG_FIRST_PIPE_INSTANCE`,
  `max_instances = 1`, `PIPE_REJECT_REMOTE_CLIENTS`) secured with an explicit
  protected current-user-SID DACL (`D:P(A;;GA;;;<user-sid>)`), non-inheritable
  in-process pre-connection, fail-closed `GetNamedPipeClientProcessId` self-PID
  verification, and a crate-internal spawn lock spanning creation/marking of
  the first inheritable child or build stdio handle through closing the last
  parent copy on both success and failure paths.
- Extend startup primary executable resolution and launch-time enforcement to
  Windows: resolve `<command>` once from operator-owned startup `--cwd` and
  startup `PATH` (probing `.exe` only — never `.bat`, `.cmd`, `.pif`, or other
  `PATHEXT` script/shortcut extensions), run diagnostic PE header checks
  (`MZ` + `PE\0\0` at `e_lfanew`) at startup and pre-launch, and invoke
  `CreateProcessW` directly with explicit `lpApplicationName` (relying on
  `NtCreateUserProcess` returning `ERROR_BAD_EXE_FORMAT` without `cmd.exe`
  fallback under operator-trusted executable directories) and standard MSVC /
  `CommandLineToArgvW` command-line quoting.
- Support native ordered UTF-16 Windows ambient environment capture
  (`GetEnvironmentStringsW`, preserving Unicode names, unpaired surrogates, and
  `=X:` drive-cwd pseudo-vars without UTF-8 round-trip or panics) and UTF-16
  ordinal case-insensitive environment equivalence and sorting
  (`CompareStringOrdinal(..., bIgnoreCase = TRUE)`) across ASCII-constrained
  operator/runtime keys (`[A-Za-z_][A-Za-z0-9_]*`), startup duplicate/collision
  refusal (including duplicate `--assign-envvar`), duplicate-aware raw-frame
  runtime `environment` intake (detecting both repeated identical JSON keys
  before `serde_json::Value` map materialization and Windows equivalent-case
  conflicts across set/set, set/unset, and unset/unset), overlay, and `null`
  unset — explicitly documenting spelling-based `--envvar-regex`
  matching against caller-submitted keys on Windows's case-insensitive OS
  namespace — and passing a sorted UTF-16 `CREATE_UNICODE_ENVIRONMENT` block
  directly to child `CreateProcessW` (while `--build-with` inherits the proxy's
  native ambient environment unchanged).
- Lift the non-Unix fail-closed gate on runtime override flags
  (`--allow-arguments`, `--arguments-regex`, `--allow-envvar-assignment`,
  `--envvar-regex`) to `#[cfg(not(any(unix, windows)))]` so Windows has full
  CLI and `restart_server` feature parity.
- Implement Windows `--build-with` execution via pinned system `cmd.exe`
  (`GetSystemDirectoryW` + `\cmd.exe`, `/d /s /c`) inside its own Job Object
  with `NUL` `stdin`, merged async output capture (`8 KiB` tail),
  `--build-timeout-ms`, and cancellation on proxy shutdown.
- Define event-specific Windows shutdown handling in the CLI binary: full
  bounded teardown and `0`/`124` exit-code guarantees on inbound upstream
  `stdin` EOF, `Ctrl-C`, and `Ctrl-Break`, with best-effort early shutdown
  trigger plus the asynchronous kernel `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
  backstop (for Job-contained members on last private Job handle close, with no
  claim of synchronous completion or exit status) for OS-forced
  `CTRL_CLOSE_EVENT` / `CTRL_SHUTDOWN_EVENT` termination.
- Enable Windows targets (`windows` in `operating_systems`, covering both
  `x86_64-pc-windows-msvc` on `windows-2025` and `aarch64-pc-windows-msvc` on
  `windows-11-arm`) in CI and add cross-platform and native Windows unit and
  integration tests covering PE-only enforcement, `.bat`/`.cmd`/`.pif`
  rejection, MSVC `argv` quoting, native UTF-16 ambient/drive env preservation,
  equivalent-key conflict refusal and alias controls, build-vs-child env split,
  fail-closed named-pipe peer verification, concurrent-launch handle isolation,
  enclosing-Job compatibility/refusal, post-create/resume fault rollback,
  leader-exits-first Job Object grandchild teardown, abrupt proxy exit with an
  independently observed in-Job grandchild, and supported Windows shutdown
  paths.

## Capabilities

### New Capabilities
<!-- None: extends existing capabilities to Windows. -->

### Modified Capabilities
- `cli-interface`: Extend startup primary executable resolution, diagnostic PE
  validation, no-shell Windows launch and MSVC `argv` parser contract,
  Windows UTF-16 ordinal case-insensitive environment validation, and platform
  support scope from Unix-only (Linux/macOS) to Linux, macOS, and Windows.
- `server-lifecycle`: Extend child and `--build-with` job ownership (atomic
  `PROC_THREAD_ATTRIBUTE_JOB_LIST` association, bounded rollback, bounded
  `ActiveProcesses == 0` confirmation), fail-closed named-pipe peer security
  and handle-inheritance isolation, event-specific Windows shutdown guarantees,
  and Windows environment composition to Windows via Win32 Job Objects and
  pinned system `cmd.exe /d /s /c`.

## Impact

- **Dependencies**: Add `[target.'cfg(windows)'.dependencies] windows-sys = "0.59"`
  with minimal feature flags (`Win32_Foundation`, `Win32_Globalization`,
  `Win32_Security`, `Win32_Security_Authorization`, `Win32_Storage_FileSystem`,
  `Win32_System_Environment`, `Win32_System_IO`, `Win32_System_JobObjects`,
  `Win32_System_Memory`, `Win32_System_Pipes`,
  `Win32_System_SystemInformation`, `Win32_System_Threading`) and `tokio` `net`
  feature (already enabled) for `tokio::net::windows::named_pipe`.
- **Modules**:
  - `src/cli.rs`, `src/cli/resolve.rs`, `src/cli/policy.rs`, `src/protocol.rs` —
    Windows `.exe`/PE resolution, native UTF-16 ambient env capture,
    duplicate-aware raw-frame runtime `environment` intake, UTF-16 ordinal
    case-insensitive env handling, and `#[cfg(not(any(unix, windows)))]` gate.
  - `src/process.rs`, `src/process/spawn.rs`, `src/process/windows.rs`,
    `src/process/windows_pipes.rs`, `src/process/windows_ops.rs` — Win32 Job
    Object ownership handle, `CreateProcessW` with
    `PROC_THREAD_ATTRIBUTE_JOB_LIST` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`,
    and DACL-protected peer-verified IOCP named pipes.
  - `src/build.rs` — Windows `--build-with` via pinned system `cmd.exe /d /s /c`
    in its own Job Object.
  - `src/bin/mcp-revolver.rs` — Event-specific Windows `ctrl_c` / `ctrl_break`
    graceful shutdown and best-effort `ctrl_close` / `ctrl_shutdown` triggers.
- **Tests & CI**: Cross-platform unit tests plus native Windows unit and
  integration tests under `tests/unit/` and `tests/integration/`, enabling
  Windows (`x86_64` and `arm64`) in `.auxiliary/configuration/copier-answers.yaml`
  and `.github/workflows/common-initializer.yaml`.
- **Documentation**: Update `README.md`, `documentation/usage.md`, and
  `CHANGELOG.md` for Windows support, supported `argv` parser assumptions, and
  host preconditions.
