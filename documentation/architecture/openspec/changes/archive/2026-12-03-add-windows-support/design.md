## Context

`mcp-revolver` 0.1.0 is published on crates.io and verified green across Linux
and macOS (`x86_64` and `arm64`). Its Unix process backend (`src/process/unix*`,
`src/build.rs`) uses direct `fork` + `setpgid(0, 0)` + `execve(2)`, atomic
`pipe2(O_CLOEXEC)` (or lock-serialized pipes on macOS), non-reaping
`waitid(WNOWAIT)` anchoring, and single-budget 40/40/20 teardown. On non-Unix
targets, 0.1 compiles cleanly as stubs that fail closed for spawning and
runtime overrides.

This change adds first-class Windows support targeting both
`x86_64-pc-windows-msvc` (`windows-2025`) and `aarch64-pc-windows-msvc`
(`windows-11-arm`) via `rust-project-common`, preserving every security and
lifecycle invariant established on Unix without relying on `cmd.exe` for
primary executables or blocking-thread wrappers for stdio pipes.

## Goals / Non-Goals

**Goals:**
- Provide full CLI, proxy, `--build-with`, and runtime override (`arguments`
  and `environment`) feature parity on Windows.
- Provide bounded teardown for Job-contained descendants on Windows via
  private, non-inheritable Win32 Job Objects
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), atomic Job association at process
  creation (`PROC_THREAD_ATTRIBUTE_JOB_LIST`, failing closed with no
  uncontained fallback on enclosing-Job or attribute-list errors), bounded
  rollback on post-create or resume faults, handle-only escalation (`stdin`
  close + bounded wait + `TerminateJobObject` with zero outbound numeric
  `GenerateConsoleCtrlEvent`), and bounded zero-active Job confirmation
  (`ActiveProcesses == 0` via `QueryInformationJobObject`), matching the
  `ManagedGroupHandle` ownership state machine (`AnchoredActive` /
  `RetiredReapOnly` / `Reaped`), sticky `TeardownOutcome`, and terminal
  `TeardownUnconfirmed` (`exit 124`).
- Enforce a strict no-shell launch contract for primary executables on Windows
  (pinned `.exe` binaries launched directly via `CreateProcessW` with explicit
  `lpApplicationName` and standard MSVC / `CommandLineToArgvW` quoting — zero
  implicit `cmd.exe` fallback).
- Provide IOCP-native cancel-safe async child/build stdio via named pipes
  protected by an explicit current-user-SID DACL, fail-closed peer-PID
  verification (`GetNamedPipeClientProcessId`), and explicit handle-inheritance
  isolation (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
- Capture the native Windows ambient environment directly as ordered UTF-16
  entries (preserving Unicode names, unpaired surrogates, and `=X:` drive-cwd
  pseudo-vars without UTF-8 conversion), enforce deterministic startup/runtime
  duplicate and equivalent-key conflict refusal, and apply UTF-16 ordinal
  case-insensitive environment semantics cleanly without duplicate environment
  block entries.
- Verify real Windows runtime behavior natively on GitHub Actions Windows
  runners (`windows-2025` `x86_64` and `windows-11-arm` `arm64`).

**Non-Goals:**
- Supporting `.bat`, `.cmd`, `.pif`, `.ps1`, `.vbs`, or `.js` files as
  `<command>` primary executables (operators wrap scripts by passing the
  native interpreter `.exe`, e.g., `python.exe script.py` or
  `node.exe dist\index.js`).
- Guaranteeing `argv` parsing fidelity for Windows executables that bypass the
  standard MSVC / `CommandLineToArgvW` parser contract in favor of custom
  `GetCommandLineW()` scanners.
- Defending against a concurrent local attacker with write permission to the
  operator-pinned executable path or its parent directories (Windows lacks
  user-space `fexecve(fd)` for PE images; operator-trusted executable
  directories are an explicit assumption, parallel to Unix).
- Unsupported legacy Windows versions prior to our supported targets (Windows
  10 / 11 / Server 2019+, verified on `windows-2025` `x86_64` and
  `windows-11-arm` `arm64`).
- Supporting Windows console pseudo-terminals (ConPTY); MCP stdio transport is
  pure binary pipe I/O.

## Decisions

### 1. Native PE `.exe` Pinning, Launch Path Trust, and MSVC `argv` Parser Contract

**Decision:** On Windows, startup primary executable resolution resolves bare
names to `.exe` only (never `PATHEXT` script/shortcut extensions such as
`.bat`, `.cmd`, `.pif`, `.ps1`, `.vbs`, or `.js`), runs a diagnostic PE header
check (`MZ` DOS magic at offset 0 and `PE\0\0` at `e_lfanew` within bounded
file size) at startup and pre-launch, and invokes `CreateProcessW` directly
with explicit `lpApplicationName` set to the pinned UTF-16 `.exe` path and
`lpCommandLine` encoded via deterministic MSVC / `CommandLineToArgvW` quoting
rules.

**Trust boundary & rationale:**
- **Path trust vs. diagnostic preflight:** Because Windows does not provide
  Unix `fexecve(fd)` for arbitrary PE images, `CreateProcessW` opens
  `lpApplicationName` by path. The startup and pre-launch PE header checks are
  explicitly **diagnostic fail-fast checks, not TOCTOU-free byte-identity
  proofs**; wrapped executables are assumed to reside in operator-trusted
  directories (matching Unix).
- **Kernel no-shell enforcement:** Even if a pinned `.exe` file were swapped
  with plain text or batch content between preflight and `CreateProcessW`,
  passing explicit `lpApplicationName` ending in `.exe` routes directly through
  `NtCreateUserProcess` and fails with `ERROR_BAD_EXE_FORMAT` — Windows only
  invokes `cmd.exe` implicitly for `.bat`/`.cmd` paths, never `.exe`.
- **Supported `argv` parser contract:** `CreateProcessW` accepts a single raw
  UTF-16 `lpCommandLine` string rather than an OS-level `argv[]` array.
  `mcp-revolver` serializes arguments using standard Microsoft C/C++ runtime
  (UCRT/MSVC) / `CommandLineToArgvW` quoting rules (used by Rust
  `std::env::args`, Python, Node.js, Go, .NET, and C/C++). Exact `argv` token
  fidelity is guaranteed for executables adhering to that parser contract, not
  for bespoke custom `GetCommandLineW()` parsers.

**Alternatives considered:**
- Allowing `.cmd`/`.bat` with custom escaping: rejected because `cmd.exe`
  quoting/expansion semantics (`&`, `|`, `%VAR%`, `^`, CVE-2024-24576) cannot
  be made categorically equivalent to direct `argv` delivery.
- Delegating to `tokio::process::Command`: rejected because it does not expose
  `PROC_THREAD_ATTRIBUTE_JOB_LIST`, `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, or
  explicit `lpApplicationName` PE-only enforcement.

### 2. Atomic Win32 Job Association, Private Authority Contract, and Handle-Only Bounded Teardown

**Decision:** Create a per-spawn unnamed, **private, non-inheritable** Job
Object (`CreateJobObjectW` with `SECURITY_ATTRIBUTES { bInheritHandle: FALSE,
lpSecurityDescriptor: NULL }`) configured with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (and no breakaway flags). `job_handle`
MUST NEVER be included in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and MUST NEVER be
exposed, handed out, or duplicated to children, builds, or external callers.
Launch the child via `CreateProcessW` with `CREATE_SUSPENDED |
CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT |
CREATE_UNICODE_ENVIRONMENT` and a two-entry `STARTUPINFOEXW` attribute list
containing both:
1. `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (strictly the child's or build's stdio
   handles — never `job_handle`), and
2. `PROC_THREAD_ATTRIBUTE_JOB_LIST` (atomically associating the new process
   with the Job Object inside `CreateProcessW` on our supported Windows 10 / 11
   / Server 2019+ targets without duplicating `job_handle` into the child's
   handle table, eliminating any pre-assignment crash window where a created
   child exists outside the Job).

Note on `CREATE_NEW_PROCESS_GROUP`: retained solely to isolate the child from
inheriting interactive `Ctrl-C` pressed on the proxy's console (so the proxy
coordinates graceful shutdown rather than the child being interrupted
asynchronously). The proxy **NEVER** invokes outbound
`GenerateConsoleCtrlEvent` against the leader's numeric PID or console group.

**Enclosing-Job & attribute-list fail-closed refusal:** If the proxy runs
inside an incompatible enclosing Job Object (e.g., nested Jobs disallowed or
conflicting limits) or `InitializeProcThreadAttributeList`,
`UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_JOB_LIST)`, or
`CreateProcessW` fails for any reason, the launch MUST fail closed with a typed
`RevolverError::ProcessSpawn` refusal and **zero fallback** to uncontained or
resumed execution.

**Authority contract & trust premises for `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:**
- Microsoft defines kill-on-close as firing when the **last handle to the Job
  Object is closed** and terminating **only processes that are members of that
  Job Object**.
- Job ownership is **lifecycle management, not a same-user security sandbox**:
  this contract assumes no external actor with privilege over the proxy
  (same-user or administrative) duplicates the proxy's private `job_handle` or
  interferes with proxy execution.
- Termination and kill-on-close apply strictly to **Job-contained members**
  (the child/build and descendants contained in the Job), not to work delegated
  to external processes or Windows services outside the Job (e.g., COM/RPC or
  Windows service activations).
- Under OS-forced termination or abrupt future drop, kill-on-close is an
  **asynchronous kernel backstop** triggered on last-handle close — never a
  claim of synchronous exit completion, graceful drain, or exit-`124`
  reporting.

**Immediate ownership & cancellation contract:**
- All post-`CreateProcessW` setup steps (`ManagedGroupHandle` wrapping,
  `ResumeThread`, `NamedPipeServer::from_raw_handle`) are synchronous
  non-blocking calls. Immediately upon `CreateProcessW` succeeding, `hProcess`
  + `job_handle` are bound into an active `ManagedGroupHandle<SystemProcessOps>`
  and `hThread` into an RAII `OwnedHandle` **before** `ResumeThread` or pipe
  registration runs.
- **Fault rollback & cooperative cancellation (coordinator-owned):** If
  `ResumeThread` or any subsequent setup step fails, `finalize_spawned_or_teardown`
  runs bounded teardown under `teardown_timeout` (`RevolverError::ProcessSpawn`
  on confirmed Job-empty cleanup; `RevolverError::TeardownUnconfirmed` on
  timeout/error). Inside `ProxyCoordinator`, spawns and rollbacks are never
  abruptly dropped via `select!` cancellation — shutdown is signalled
  cooperatively via `shutdown_rx`, so the coordinator drives any active
  teardown/rollback to its deterministic terminal `Confirmed` or
  `TeardownUnconfirmed` (exit `124`) outcome.
- **Abrupt external future drop (library caller backstop):** If an external
  library caller drops an in-flight `spawn_child_process` or
  `finalize_spawned_or_teardown` future mid-rollback (so the caller can no
  longer await or observe a return value), `ManagedGroupHandle::drop` executes
  its state-gated explicit termination + Job-close backstop: in
  `AnchoredActive`, it calls `TerminateJobObject` (immediately revoking
  termination authority) and drops its private `job_handle` (engaging the
  asynchronous kernel `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` backstop on last
  handle close). This drop backstop is explicitly distinct from cooperative
  coordinator cleanup and makes no claim of synchronous exit proof or
  confirmation verdict.

**Handle-only teardown & Job-empty confirmation (single budget):**
- `SystemProcessOps` holds per-handle `#[cfg(windows)]` private kernel
  `OwnedHandle`s (`process_handle` + `job_handle`, created only via
  `pub(crate)` spawn paths so `SystemProcessOps` remains unconstructible
  externally — zero global PID tables and immune to PID recycling).
- `poll_exit_nonreaping`: `WaitForSingleObject(process_handle, 0)` +
  `GetExitCodeProcess`.
- **Phase 1 (Graceful `stdin` close + bounded wait, up to 80% of
  `teardown_timeout`, preserving the reserved 20% floor):** Close child `stdin`
  (MCP stdio's canonical graceful shutdown trigger; `--build-with` has `NUL`
  `stdin`) and poll `WaitForSingleObject(process_handle, 0)` non-reapingly
  until the leader exits or the graceful deadline expires. **Zero outbound
  numeric `GenerateConsoleCtrlEvent` calls are ever emitted** (Windows console
  process groups and console attachment are not Job membership, and holding
  `hProcess`/`job_handle` does not establish ownership of all recipients of a
  numeric console-group event).
- **Phase 2 (Handle-based Job termination):** While still `AnchoredActive`
  (including when the leader exited early before an in-Job descendant), call
  `TerminateJobObject(job_handle, 1)` once via the private owned Job handle,
  immediately revoking termination authority (`RetiredReapOnly`).
- **Phase 3 (Reserved 20% + unused earlier remainder, bounded by
  `total_deadline`):**
  1. Wait non-blockingly (`WaitForSingleObject(process_handle, 0)`) until the
     leader exits and collect its exit code (`Reaped`).
  2. Because `TerminateJobObject` completes descendant kernel exits
     asynchronously (notably when a leader exited before its grandchild),
     continue read-only polling of `QueryInformationJobObject(job_handle,
     JobObjectBasicAccountingInformation)` within the remaining budget with
     **zero additional termination calls**:
     - `ActiveProcesses == 0` -> `TeardownOutcome::Confirmed { exit_code }`.
     - OS query error -> sticky `TeardownOutcome::Unconfirmed`.
     - `total_deadline` expires with `ActiveProcesses > 0` -> sticky
       `TeardownOutcome::Unconfirmed` (distinguishing timeout from success and
       latching terminal `TeardownUnconfirmed` exit `124`).

**Alternatives considered:**
- Outbound `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid)` on teardown:
  rejected because Windows console process groups are not Job membership;
  holding leader/Job handles does not prove exclusive ownership of all
  recipients of a numeric console-group event, and `GenerateConsoleCtrlEvent`
  has real side effects even when return codes are ignored.
- Post-create `AssignProcessToJobObject` without `PROC_THREAD_ATTRIBUTE_JOB_LIST`:
  rejected because a proxy crash between `CreateProcessW` and
  `AssignProcessToJobObject` would leave an unassigned process uncovered by
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
- Falling back to uncontained execution if an enclosing Job rejects
  `PROC_THREAD_ATTRIBUTE_JOB_LIST`: rejected because uncontained spawns break
  Job teardown invariants; launch must fail closed with `ProcessSpawn`.
- Single instantaneous `QueryInformationJobObject` check right after leader
  exit: rejected because a leader-exits-first child can already be exited while
  its grandchild is still finishing asynchronous `TerminateJobObject` teardown,
  causing false `TeardownUnconfirmed` failures.

### 3. DACL-Protected, Peer-Verified IOCP Named Pipes + Handle-List Isolation

**Decision:** For child `stdin`, `stdout`, `stderr` (and `--build-with` merged
output), construct single-instance local named pipes
(`\\.\pipe\mcp-revolver-<pid>-<seq>-<random128>`) with fail-closed local peer
isolation before any `CreateProcessW` call or stdio byte transfer:
1. Build an explicit protected current-user-SID `SECURITY_DESCRIPTOR` via
   `OpenProcessToken` + `GetTokenInformation(TokenUser)` +
   `ConvertSidToStringSidW` +
   `ConvertStringSecurityDescriptorToSecurityDescriptorW("D:P(A;;GA;;;<user-sid>)")`
   (failing closed on any error — never passing a `NULL` default DACL, which
   Microsoft documents as granting broad `Everyone` read access).
2. Create the server handle via `CreateNamedPipeW` with
   `FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE`,
   `PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS`, `nMaxInstances = 1`, and the
   protected `SECURITY_ATTRIBUTES` (`bInheritHandle = FALSE`).
3. Immediately open the synchronous client end in-process via `CreateFileW`
   with **`bInheritHandle = FALSE`** (non-inheritable, consuming the sole
   instance slot). For `--build-with`, open `NUL` with `bInheritHandle = FALSE`
   as well.
4. Call `GetNamedPipeClientProcessId(server_handle, &client_pid)` and verify
   `client_pid == GetCurrentProcessId()` while **all** client handles remain
   non-inheritable. If the call fails or `client_pid` does not match the
   current process (e.g., a racing local peer connected first), fail closed
   immediately, close all handles, and abort the spawn before any handle is
   ever marked inheritable, `CreateProcessW` is called, or stdio I/O occurs.
5. Acquire the crate-internal `INHERIT_SPAWN_LOCK` **before** marking the first
   child or build stdio handle inheritable (`SetHandleInformation(h,
   HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)`), and hold `INHERIT_SPAWN_LOCK`
   continuously across:
   - marking the child/build stdio handles (`stdin_r`, `stdout_w`, `stderr_w`,
     or `NUL` + merged output handle for `--build-with`) inheritable,
   - building `STARTUPINFOEXW` (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST` +
     `PROC_THREAD_ATTRIBUTE_JOB_LIST`) and invoking `CreateProcessW`, and
   - closing/dropping the parent's copies of **every** inheritable child or
     build stdio handle (via RAII drop scope nested strictly inside the lock
     guard, guaranteeing every inheritable handle is closed on **both** success
     and every error/early-return path before `INHERIT_SPAWN_LOCK` is
     released).
6. Wrap each verified non-inheritable server handle into
   `tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle`
   (IOCP-native, cancel-safe in `tokio::select!`, zero blocking-pool threads).

**Separate host precondition:** `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` controls
which handles *our* `CreateProcessW` inherits — it does not authenticate named
pipe peers (handled by steps 1–4 above) and cannot prevent an unrelated host
`CreateProcess(..., bInheritHandles = TRUE)` *without* an attribute list from
inheriting our temporary inheritable child/build ends while `INHERIT_SPAWN_LOCK`
is held. That host precondition is documented explicitly on public Windows
embedding APIs (`spawn_child_process`, `run_build_command`, `ProxySession`).

### 4. Event-Specific Windows Shutdown Guarantees

**Decision:** Differentiate interactive graceful shutdown events from OS-forced
console termination events per Microsoft's `HandlerRoutine` specification:
- **Upstream `stdin` EOF, `Ctrl-C`, and `Ctrl-Break`**
  (`tokio::signal::windows::ctrl_c()` and `ctrl_break()`): trigger immediate
  `shutdown_tx`, execute the full bounded `--shutdown-timeout-ms` teardown and
  outbound drain, and guarantee exact exit codes (`0` on clean completion;
  `124` on `TeardownUnconfirmed` or stalled stdout drain). Verified with native
  Windows tests.
- **OS-forced `CTRL_CLOSE_EVENT` and `CTRL_SHUTDOWN_EVENT`**: Windows can
  forcibly terminate the process as soon as the handler returns or its short OS
  deadline (~5 s) expires, and system shutdown delivery depends on session
  type. `mcp-revolver` hooks `ctrl_close()` / `ctrl_shutdown()` only as a
  **best-effort early shutdown trigger** to start cleanup immediately, while
  relying on asynchronous kernel **`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`** on
  close of the proxy's last private Job handle as the backstop for
  Job-contained child/grandchild processes if Windows kills the proxy early
  (making no claim of synchronous exit completion, graceful drain, exit-`124`
  reporting, or termination of work delegated to external processes/services
  outside the Job).

### 5. Windows `--build-with` via Pinned System `cmd.exe /d /s /c`

**Decision:** On Windows, `spawn_build_shell` resolves `cmd.exe` from
`GetSystemDirectoryW` + `\cmd.exe` (verified PE binary; never bare `cmd.exe`
from runtime `PATH`), runs `cmd.exe /d /s /c "<command>"` (`/d` disables
AutoRun registry execution; `/s` gives predictable outer-quote stripping) in
its own private, non-inheritable, atomically associated Job Object
(`PROC_THREAD_ATTRIBUTE_JOB_LIST` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
failing closed with `RevolverError::ProcessSpawn` on enclosing-Job or
attribute-list failure with zero uncontained fallback) with `NUL` on `stdin`
and one merged peer-verified named-pipe client handle wired to both `stdout`
and `stderr` under `INHERIT_SPAWN_LOCK` and `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
(per §3), inheriting the proxy's native ambient environment unchanged
(`lpEnvironment = NULL` in `CreateProcessW`, distinct from the child's resolved
environment block).

### 6. Native UTF-16 Environment Capture, Conflict Refusal, and Policy Boundary

**Decision:** Define a single OS-compatible Windows environment model built on
native UTF-16 entries and `CompareStringOrdinal(..., bIgnoreCase = TRUE)`
(`Win32::Globalization`, with an equivalent UTF-16 ordinal uppercase comparator
in cross-platform unit tests):
- **Native ordered UTF-16 ambient capture (no UTF-8 round-trip or panic):** On
  Windows, capture the process's ambient environment directly via
  `GetEnvironmentStringsW` / `FreeEnvironmentStringsW` as ordered raw UTF-16
  `(name_u16, value_u16)` pairs (splitting `=X:=<path>` drive-cwd pseudo-vars
  on the first `=` at index `>= 1`), preserving non-ASCII Unicode variable
  names, unpaired UTF-16 surrogates, and `=X:` drive entries without converting
  through `String`/`BTreeMap` or panicking. If an anomalous ambient block
  contains duplicate equivalent keys, resolve deterministically in native
  `GetEnvironmentStringsW` enumeration order (last-wins in native order, never
  UTF-8 map order).
- **Deterministic startup and runtime conflict refusal:**
  - Startup `--inherit-envvar` and `--assign-envvar` names and runtime
    `environment` JSON keys remain constrained to ASCII POSIX names
    (`[A-Za-z_][A-Za-z0-9_]*`), where UTF-16 ordinal case-insensitive
    comparison is exact and identical to ASCII case-insensitive comparison.
  - At startup, duplicate `--inherit-envvar` names, duplicate `--assign-envvar`
    names, and collisions between `--inherit-envvar` and `--assign-envvar` are
    rejected fail-closed (using UTF-16 ordinal case-insensitive equivalence on
    Windows, e.g., `--assign-envvar Foo=1 --assign-envvar FOO=2` is refused).
  - At runtime, because `serde_json::from_str::<Value>` silently collapses
    repeated identical object keys during map materialization, `src/protocol.rs`
    uses duplicate-aware raw-frame `environment` intake (a `serde::de::Visitor`
    scanning `params.arguments.environment` directly from the raw JSON-RPC
    frame before map materialization) to preserve every submitted entry as an
    ordered sequence. If a runtime `environment` JSON object contains either
    (a) repeated identical keys in the raw JSON frame (e.g.,
    `{"APP_FLAG": "1", "APP_FLAG": null}` or `{"APP_FLAG": "1", "APP_FLAG": "2"}`,
    rejected on all platforms) or (b) on Windows, two or more keys equivalent
    under UTF-16 ordinal case-insensitive comparison (whether set/set, set/null,
    or null/null, e.g., `{"Foo": "1", "FOO": "2"}` or `{"Foo": "1", "FOO": null}`),
    the proxy refuses the call fail-closed (`isError: true`, leaving the live
    child untouched) rather than collapsing duplicates or depending on JSON or
    `BTreeMap` iteration order.
- **Explicit spelling-based `--envvar-regex` policy choice:** `--envvar-regex`
  remains a verbatim full-match check against the caller-submitted JSON key
  spelling (matching Unix behavior), while mutation and `null` deletion act on
  the UTF-16 ordinal case-insensitive effective Windows variable identity.
  Because the Windows OS environment namespace is case-insensitive,
  `--envvar-regex` checks **key spelling, not a case-sensitive OS namespace**:
  a lowercase-only pattern such as `^[a-z_]+$` would admit `"path"` and mutate
  Windows `PATH`/`Path`. Restrictions intended to protect an OS variable MUST
  cover all equivalent spellings (documented explicitly in specs and
  `documentation/usage.md`; operators should use explicit name-prefix
  allowlists and opt into `(?i)` when accepting multiple case spellings).
- **Child block serialization vs. `--build-with` split:** For child spawns,
  apply `--clear-environment` / `--inherit-envvar`, overlay startup
  `--assign-envvar` and authorized runtime `environment` entries/deletions
  against the native UTF-16 entries (matching via `CompareStringOrdinal`, so
  `=X:` drive entries can never collide with ASCII `[A-Za-z_][A-Za-z0-9_]*`
  names), and sort the final UTF-16 `CREATE_UNICODE_ENVIRONMENT` block using
  `CompareStringOrdinal(..., bIgnoreCase = TRUE)`. `--build-with` does not pass
  this block and inherits the proxy's native ambient environment unchanged.

### 7. `windows-sys = "0.59"` Dependency and Windows CI Matrix

**Decision:** Depend on `windows-sys = "0.59"` (`[target.'cfg(windows)'.dependencies]`)
with minimal Win32 feature flags only (aligning with `tokio` 1.x's own
`windows-sys` baseline to avoid duplicate bindings in the dependency tree),
and add `windows` to `operating_systems` via Copier (`copier update`) so
`.github/workflows/common-initializer.yaml` includes both `windows/x86_64`
(`windows-2025`) and `windows/arm64` (`windows-11-arm`) in dev and release CI
gates.

## Risks / Trade-offs

- **[Risk] Windows children that ignore closed `stdin` do not receive a console break signal prior to `TerminateJobObject`** →
  Mitigation: Closing child `stdin` is the canonical MCP stdio graceful-exit
  mechanism (matching headless/piped Windows deployments where no console
  exists), avoiding unverified numeric console-group side effects via
  `GenerateConsoleCtrlEvent`; any child that does not exit within the
  graceful `stdin`-close window is terminated cleanly via handle-anchored
  `TerminateJobObject` + bounded `ActiveProcesses == 0` confirmation.
- **[Risk] Proxy launched inside an incompatible enclosing Job Object on Windows** →
  Mitigation: Fail closed with a typed `RevolverError::ProcessSpawn` launch
  refusal (zero uncontained fallback) and verify both compatible nested Jobs
  and incompatible enclosing-Job refusal natively on Windows CI.
- **[Risk] Spelling-based `--envvar-regex` on Windows's case-insensitive OS namespace** →
  Mitigation: Document explicitly that `--envvar-regex` checks caller-submitted
  spelling rather than a case-sensitive OS namespace, so operators must protect
  sensitive Windows variables across all equivalent spellings (e.g., via
  name-prefix allowlists rather than case-only patterns like `^[a-z_]+$`).
- **[Risk] Unrelated third-party `CreateProcessW(..., bInheritHandles = TRUE)` without an attribute list in an embedded library host** →
  Mitigation: `mcp-revolver` serializes its own `HANDLE_FLAG_INHERIT` +
  `CreateProcessW` window with a crate-internal lock and documents the Windows
  host precondition separately from named-pipe peer security on
  `spawn_child_process`, `run_build_command`, and `ProxySession`.
- **[Risk] `--clear-environment` on Windows strips `SystemRoot`, which breaks WinSock/DLL loading in many Windows binaries** →
  Mitigation: Preserve faithful empty-base semantics (no hidden injection) and
  document clearly in `documentation/usage.md` that Windows `--clear-environment`
  invocations typically pass `--inherit-envvar SystemRoot` (and `PATHEXT`/`TEMP`
  as needed).
- **[Risk] `windows-11-arm` GitHub Actions runner queue times** →
  Mitigation: `rust-project-common` already maps `windows/arm64` to
  `windows-11-arm` (`aarch64-pc-windows-msvc`); never claim native Windows
  verification until both `x86_64` and `arm64` Windows CI gates pass green.
- **[Risk] `tests/integration/harness.rs` fake MCP server uses a `#!/path/to/python3` shebang script, which Windows cannot execute directly via PE-only `CreateProcessW`** →
  Mitigation: On Windows, update test fixtures to launch the native `python.exe`
  binary (`python.exe <script_path>` via default args) while keeping Unix tests
  exercising direct shebang scripts.
