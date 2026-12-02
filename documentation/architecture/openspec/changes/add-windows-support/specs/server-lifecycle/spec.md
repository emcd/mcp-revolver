## MODIFIED Requirements

### Requirement: Optional Pre-Restart Build Command
The proxy SHALL execute `--build-with <COMMAND>` (when configured) in the
resolved working directory in its own OS process isolation unit (Unix process
group via `/bin/sh -c`; Windows private, non-inheritable Win32 Job Object with
`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, never exposed/duplicated or placed in
`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, atomically associated at creation via
`PROC_THREAD_ATTRIBUTE_JOB_LIST` — failing closed with typed launch refusal and
zero uncontained fallback on incompatible enclosing Jobs or attribute-list
errors — running pinned system `cmd.exe /d /s /c`, resolved from
`GetSystemDirectoryW` + `\cmd.exe` rather than runtime `PATH`, and inheriting
the proxy's native ambient environment unchanged) under `--build-timeout-ms`,
with `stdin` null (`/dev/null` on Unix; `NUL` on Windows) and `stdout`/`stderr`
captured into a bounded `8 KiB` output tail, cancellable on proxy shutdown.
After every build exit (success, failure, timeout, or cancellation), the proxy
SHALL perform identity-anchored process-group/job teardown (on Unix: holding
the build leader unreaped via non-reaping observation until after signalling
`-pgid`, then reaping once and checking `kill(-pgid, 0) == ESRCH` at the reap
boundary with no post-reap signals; on Windows: handle-only teardown with zero
outbound `GenerateConsoleCtrlEvent`, terminating the Job Object once via
`TerminateJobObject` while anchored, revoking termination authority, waiting
non-blockingly on the leader handle, and polling read-only
`QueryInformationJobObject` within the remaining teardown budget with zero
additional termination calls until `ActiveProcesses == 0` or budget expiry) so
in-group or in-job descendants do not linger. If the build exits non-zero,
times out, or fails to spawn (with confirmed teardown), the proxy MUST leave
the currently running child untouched and return `isError: true` with the
status and captured output tail. If build teardown cannot be confirmed, the
proxy MUST permanently revoke the build handle's signal/termination authority
and latch terminal `TeardownUnconfirmed` for that diagnostic build ID
**separately** from any positively owned live child server handle: a live child
continues forwarding ordinary requests (and receives its own clean
identity-anchored teardown on proxy shutdown), `restart_server` returns
`isError: true` with `teardownUnconfirmed: true` and accurate
`backend.running: true`, no further builds or child spawns are ever permitted,
no stale signal or probe is sent to the retired build ID, and proxy shutdown
exits `124`. Note: `--build-with` executes an operator-configured shell command
(not a sandbox), and any client on the MCP connection may trigger it and
receive the bounded `8 KiB` output tail, so operators must keep secrets out of
build output/arguments and choose the build environment accordingly.

#### Scenario: Failed build preserves running child
- **WHEN** `--build-with` exits with status `1` during `restart_server`
- **THEN** the build process group or Job Object is swept cleanly, the existing
  child process remains running with the same PID, and `restart_server` returns
  `isError: true` with `build.exitCode: 1`, `backend.restarted: false`, and
  the build output tail

#### Scenario: Hung build times out and leaves live child untouched
- **WHEN** `--build-with` exceeds `--build-timeout-ms`
- **THEN** the proxy terminates and sweeps the build process group or Job
  Object, leaves the existing child running untouched, and returns
  `isError: true` reporting the build timeout

#### Scenario: Successful build precedes child restart
- **WHEN** `--build-with` exits with status `0` during `restart_server`
- **THEN** the proxy confirms build cleanup, proceeds to tear down and respawn
  the child, and returns `isError: false` with `build.ran: true`,
  `build.exitCode: 0`, and `backend.restarted: true`

### Requirement: Stateless Runtime Arguments Override and Boundary-Preserving Validation
The proxy SHALL keep runtime `arguments` on the restart tool disabled by
default and enable them only when `--arguments-regex <PATTERN>` or
`--allow-arguments` is set.
- When disabled, any `restart_server` call passing `arguments` SHALL return a
  tool result with `isError: true` explaining that runtime arguments require
  `--arguments-regex` or `--allow-arguments`.
- When enabled and `arguments` is omitted, the proxy SHALL launch the child
  with the startup default arguments from `-- <command> [args...]` (stateless;
  no sticky override state across restarts).
- When enabled and `arguments` (`string[]`) is provided, the proxy SHALL reject
  NUL (`0x00`) bytes unconditionally and execute the startup-pinned absolute
  executable path directly with `arguments` (direct `execve` on Linux/macOS;
  direct `CreateProcessW` with explicit `lpApplicationName` on a verified
  native PE `.exe` and standard MSVC / `CommandLineToArgvW` command-line
  quoting on Windows — no shell interpolation on any supported platform). On
  Windows, exact `argv` token boundary fidelity is defined for executables that
  parse `GetCommandLineW()` using standard MSVC / `CommandLineToArgvW` rules
  (including Rust, Python, Node.js, Go, .NET, and C/C++), not for executables
  implementing bespoke non-standard command-line parsers.
- When `--arguments-regex <PATTERN>` is set, the proxy SHALL enforce a
  categorical token pre-check before joining — rejecting any empty token `""`,
  any ASCII control byte (`0x00..=0x1F`, `0x7F`), or any ASCII whitespace
  (`0x20`, `\t`, `\v`, `\f`) inside a token so `arguments.join(" ")` is
  strictly injective with the executed `argv` shape (under POSIX `argv` on Unix
  and standard MSVC / `CommandLineToArgvW` parsing on Windows) — and then match
  `arguments.join(" ")` against `\A(?:<PATTERN>)\z` (`multi_line(false)`,
  `dot_matches_new_line(false)`) before running any build or stopping the live
  child. Any mismatch MUST return `isError: true` while leaving the live child
  untouched. Note: primary-executable pinning and regex validation restrict
  which binary launches and token shapes, not the runtime behavior of the
  trusted executable, its dynamic loader, dependencies, or filesystem.

#### Scenario: Runtime arguments rejected when disabled by default
- **WHEN** neither `--arguments-regex` nor `--allow-arguments` is configured
  and a client calls `restart_server` with `arguments: ["--debug"]`
- **THEN** the running child is untouched and `restart_server` returns
  `isError: true`

#### Scenario: Omitting arguments reverts to startup defaults
- **WHEN** a client restarts once with `arguments: ["--log-level", "debug"]`
  and later calls `restart_server` with `{}`
- **THEN** the second restart spawns the child with the original startup
  arguments from `-- <command> [args...]` and echoes them in the response

#### Scenario: Single token containing space cannot masquerade as two tokens
- **WHEN** `--arguments-regex '^--log-level debug$'` is configured and a
  client calls `restart_server` with `arguments: ["--log-level debug"]` (one
  token containing `0x20`)
- **THEN** the categorical boundary pre-check rejects the call before regex
  matching, the running child is untouched, and `restart_server` returns
  `isError: true`

#### Scenario: Control byte rejected categorically regardless of regex pattern
- **WHEN** `--arguments-regex '^--log-level\s+.*$'` is configured and a
  client calls `restart_server` with `arguments: ["--log-level", "debug\n--evil"]`
- **THEN** the categorical control-byte check rejects `0x0A` before regex
  matching, the running child is untouched, and `restart_server` returns
  `isError: true`

#### Scenario: Windows argument quoting round-trips special characters under MSVC parser contract
- **WHEN** on Windows a client restarts a native PE executable using standard
  MSVC / `CommandLineToArgvW` parsing with `--allow-arguments` and arguments
  containing spaces, quotes, backslashes, or `cmd.exe` metacharacters (`&`,
  `|`, `%PATH%`)
- **THEN** `CreateProcessW` delivers the exact verbatim `argv` entries to the
  child without shell expansion or splitting

### Requirement: Child Environment Inheritance, Assignments, and Runtime Overrides
The proxy SHALL construct the child server's environment using Cistella-style
acceptances and assignments while leaving `--build-with` on the proxy's native
ambient environment unchanged:
- On Windows, the proxy SHALL capture the ambient environment natively as
  ordered UTF-16 entries (`GetEnvironmentStringsW` / `FreeEnvironmentStringsW`,
  splitting `=X:` drive-cwd entries on the first `=` at index `>= 1`),
  preserving non-ASCII Unicode variable names, unpaired UTF-16 surrogates, and
  `=X:` drive-cwd pseudo-variables without UTF-8 conversion or panicking.
- When neither `--clear-environment` nor `--inherit-envvar` is specified, the
  child base environment SHALL inherit the proxy's ambient environment (on
  Windows, deduplicating any anomalous equivalent ambient entries in native
  `GetEnvironmentStringsW` enumeration order — never UTF-8 `BTreeMap` sort
  order — and sorting the final child `CREATE_UNICODE_ENVIRONMENT` block using
  `CompareStringOrdinal(..., bIgnoreCase = TRUE)`).
- When `--clear-environment` or one or more `--inherit-envvar <NAME>` flags are
  specified, the child SHALL start from an empty environment and inherit only
  the explicitly named ambient variables (when present; matched case-sensitively
  on Unix and using UTF-16 ordinal case-insensitive equivalence on Windows).
- Startup `--assign-envvar <NAME>=<VALUE>` entries (already checked for
  duplicates and `--inherit-envvar` collisions at startup) SHALL be overlaid
  onto the child base environment on startup and every restart (not constrained
  by `--envvar-regex`; replacing any existing equivalent key under UTF-16
  ordinal case-insensitive comparison on Windows to prevent duplicate
  environment entries).
- Runtime `environment` on `restart_server` SHALL be disabled by default and
  enabled only when `--envvar-regex <PATTERN>` or `--allow-envvar-assignment`
  is configured. When disabled, any `restart_server` call supplying
  `environment` SHALL return `isError: true` while leaving the live child
  untouched.
- When enabled and `environment` is omitted, the child SHALL be launched with
  only the startup base environment plus `--assign-envvar` defaults (stateless;
  no sticky overrides across restarts).
- When enabled and `environment` (a JSON object mapping variable names to
  string values or `null`) is supplied:
  - Every key MUST be a valid ASCII POSIX env-var name
    (`[A-Za-z_][A-Za-z0-9_]*`), and string values MUST NOT contain NUL or
    control characters (except tab).
  - Runtime `environment` intake MUST inspect the raw JSON-RPC wire frame
    before `serde_json::Value` / map materialization (duplicate-aware decoding)
    so repeated identical keys in the raw JSON object (e.g.,
    `{"APP_FLAG": "1", "APP_FLAG": null}` or `{"APP_FLAG": "1", "APP_FLAG": "2"}`)
    are never silently collapsed by the JSON decoder. If a single runtime
    `environment` JSON object contains repeated identical keys (on any platform)
    or, on Windows, two or more keys that are equivalent under UTF-16 ordinal
    case-insensitive comparison (whether set/set, set/null, or null/null, e.g.,
    `{"Foo": "1", "FOO": "2"}` or `{"Foo": "1", "FOO": null}`), the proxy MUST
    refuse the call fail-closed (`isError: true`, leaving the running child
    untouched) rather than collapsing duplicates or depending on JSON or map
    iteration order.
  - If `--envvar-regex` is set, every key MUST match the full-match regex
    (`\A(?:<PATTERN>)\z`, `multi_line(false)`, `dot_matches_new_line(false)`)
    against the caller-submitted key spelling verbatim. On Windows, this is an
    explicit spelling-based policy choice (not a case-sensitive OS namespace):
    because mutation and `null` deletion operate on the UTF-16 ordinal
    case-insensitive effective Windows variable identity, operators MUST NOT
    rely on letter case to exclude sensitive OS variables (restrictions on an
    OS variable MUST cover all equivalent spellings, e.g., using explicit
    name-prefix allowlists and `(?i)` when accepting case variants).
  - String values assign/override the variable and `null` removes/unsets an
    inherited or assigned variable for that launch only (replacing or removing
    any existing equivalent key under UTF-16 ordinal case-insensitive
    comparison on Windows). Validation failure MUST return `isError: true` and
    leave the running child untouched. Runtime child `PATH` overrides MUST NOT
    change which primary executable is launched (the primary executable path is
    pinned at startup from operator-owned inputs). Note: variable name
    validation restricts which names may be modified, not the runtime behavior
    of an allowed variable value (e.g., loader/interpreter vars or downstream
    subcommand lookup) or executable.

#### Scenario: Runtime environment rejected when disabled by default
- **WHEN** neither `--envvar-regex` nor `--allow-envvar-assignment` is set and
  a client calls `restart_server` with `environment: { "RUST_LOG": "debug" }`
- **THEN** the running child is untouched and `restart_server` returns
  `isError: true`

#### Scenario: Runtime assignment and null deletion validated by regex
- **WHEN** `--assign-envvar RUST_LOG=info --envvar-regex '^AGENTMUX_.*$'` is
  configured and a client calls `restart_server` with
  `environment: { "AGENTMUX_BUNDLE": "qa", "AGENTMUX_SESSION": null }`
- **THEN** both keys match `--envvar-regex`, the restarted child sees
  `RUST_LOG=info`, `AGENTMUX_BUNDLE=qa`, and no `AGENTMUX_SESSION`, while a
  subsequent `restart_server({})` reverts to the startup defaults

#### Scenario: Windows native UTF-16 ambient/drive entries, equivalent-spelling override/unset, and build-vs-child split
- **WHEN** on Windows the native ambient environment contains `Path=C:\Windows`,
  `App_Flag=old`, a non-ASCII Unicode variable, and a `=C:` drive-cwd
  pseudo-variable, `--envvar-regex '^APP_.*$'` is configured, and a client
  calls `restart_server` with `environment: { "APP_FLAG": null }` (and
  optionally a `--build-with` command)
- **THEN** the child inherits native UTF-16 Unicode and `=C:` drive entries
  without UTF-8 conversion errors, sees `App_Flag` removed for that launch only
  without duplicate keys in a UTF-16 ordinal case-insensitively sorted block,
  while `--build-with` continues to inherit the proxy's native ambient
  environment unchanged

#### Scenario: Runtime environment rejects raw-frame duplicate keys and Windows equivalent-key conflicts fail-closed
- **WHEN** runtime environment overrides are enabled and a client sends a raw
  JSON-RPC `restart_server` frame containing either (a) repeated identical keys
  such as `{"APP_FLAG": "1", "APP_FLAG": null}` (on any platform), or (b) on
  Windows, case-equivalent keys such as `{"App_Flag": "1", "APP_FLAG": "2"}` or
  `{"App_Flag": "1", "APP_FLAG": null}`
- **THEN** duplicate-aware raw-frame intake refuses the call fail-closed
  (`isError: true`) before map materialization without collapsing keys or
  depending on map iteration order, and the running child is untouched

#### Scenario: Disallowed runtime environment key rejected without stopping child
- **WHEN** `--envvar-regex '^AGENTMUX_.*$'` is configured and a client calls
  `restart_server` with `environment: { "LD_PRELOAD": "/tmp/lib.so" }`
- **THEN** validation fails, the running child is untouched, and
  `restart_server` returns `isError: true`

#### Scenario: Opt-in hermetic child environment isolates from ambient env
- **WHEN** the proxy is started with `--inherit-envvar PATH --assign-envvar APP_MODE=test`
- **THEN** the child receives only `PATH` (if set in ambient env) and
  `APP_MODE=test`, while `--build-with` continues to inherit the proxy's full
  ambient environment

### Requirement: Identity-Anchored Process-Group Ownership, Bounded Teardown, and Crash Resilience
The proxy SHALL manage teardown for every owned child server and `--build-with`
isolation unit:
- On Unix (Linux and macOS), each owned child or build runs in its own process
  group (`setpgid(0, 0)` -> `pgid == leader_pid`), covering the direct process
  and all descendants remaining in that process group (excluding descendants
  that explicitly detach via `setsid()`/`setpgid()`, which require outer
  container/cgroup confinement; Landlock alone does not track or reclaim
  detached descendants).
- On Windows, each owned child or build runs inside its own **private,
  non-inheritable** Win32 Job Object (`bInheritHandle = FALSE`, never included
  in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, and never exposed, handed out, or
  duplicated to children, builds, or external callers) configured with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (without breakaway flags set),
  atomically associated at process creation via `STARTUPINFOEXW`
  `PROC_THREAD_ATTRIBUTE_JOB_LIST` alongside stdio-only
  `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, launched with `CREATE_SUSPENDED |
  CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT |
  CREATE_UNICODE_ENVIRONMENT` (`CREATE_NEW_PROCESS_GROUP` is used solely for
  inbound `Ctrl-C` console isolation; the proxy MUST NEVER issue outbound
  numeric `GenerateConsoleCtrlEvent`). If the proxy runs inside an incompatible
  enclosing Job Object or `PROC_THREAD_ATTRIBUTE_JOB_LIST` / attribute-list
  setup or `CreateProcessW` fails, launch MUST fail closed with a typed
  `RevolverError::ProcessSpawn` refusal and **zero fallback** to uncontained or
  resumed execution. All child and build stdio handles MUST be created
  initially non-inheritable and only marked inheritable under a crate-internal
  spawn lock that remains held continuously from marking the first inheritable
  handle through closing the last parent copy of those handles on both success
  and every error path. Immediately upon `CreateProcessW` returning success —
  before `ResumeThread` or any fallible post-spawn setup — the proxy MUST bind
  the returned `hProcess` and private `job` into an active `ManagedGroupHandle`
  (wrapping `hThread` in RAII `OwnedHandle`):
  - On synchronous `ResumeThread` or post-spawn setup failure, or on
    cooperative coordinator shutdown (`shutdown_rx`), the owning coordinator
    drives bounded teardown under `teardown_timeout` to a deterministic
    terminal result (`RevolverError::ProcessSpawn` / `Confirmed` when Job-empty
    cleanup is confirmed; `RevolverError::TeardownUnconfirmed` / exit `124`
    otherwise).
  - If an external library caller abruptly drops an in-flight spawn or rollback
    future without awaiting completion, `ManagedGroupHandle::drop` executes its
    state-gated explicit `TerminateJobObject` + private Job-handle close
    backstop (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), explicitly distinct from
    cooperative coordinator cleanup and making no claim of synchronous exit
    proof or confirmation verdict.
  Because `PROC_THREAD_ATTRIBUTE_JOB_LIST` associates the Job atomically inside
  `CreateProcessW` on our supported Windows targets, there is no pre-assignment
  crash window where a created child lacks Job membership. Per Microsoft's Job
  Object contract, `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` fires when the **last
  handle to the Job Object is closed** and applies strictly to **Job-contained
  members** (lifecycle management, not a same-user security sandbox: assumes no
  external actor with privilege over the proxy duplicates the private Job
  handle, does not cover work delegated to external processes or Windows
  services outside the Job, and makes no claim of synchronous exit completion
  or status reporting under forced termination).
- On Windows, every stdio named pipe MUST be created with an explicit protected
  current-user-SID DACL (`D:P(A;;GA;;;<user-sid>)` — never a `NULL` default
  DACL), `FILE_FLAG_FIRST_PIPE_INSTANCE`, `nMaxInstances = 1`, and
  `PIPE_REJECT_REMOTE_CLIENTS`, pre-connected in-process via non-inheritable
  `CreateFileW`, and verified via `GetNamedPipeClientProcessId` matching
  `GetCurrentProcessId()` **before** marking any handle inheritable, calling
  `CreateProcessW`, or transmitting any stdio data (failing closed on any
  security-descriptor or peer-PID verification failure).

Each managed handle MUST track explicit signal/termination authority separately
from reap state (`AnchoredActive` -> `RetiredReapOnly` / `Reaped`) and retain
its sticky terminal `TeardownOutcome`:
- On Unix, the proxy holds the direct group leader unreaped (observing exit
  exclusively and non-reapingly via `WNOWAIT`, with `SIGCHLD` validated as
  `SIG_DFL` without `SA_NOCLDWAIT` before `fork()` and no competing waiter) as
  the durable PGID identity anchor while `AnchoredActive`, permanently revokes
  signal authority upon final `SIGKILL`/retirement, reap timeout,
  `ECHILD`/lost proof, or reaping, and MUST NEVER send any signal to `-pgid`
  once signal authority is revoked (including during escalation, crash/build
  cleanup, shutdown, and `Drop`).
- On Windows, ownership is anchored by the kernel-refcounted leader process
  `OwnedHandle` and Job Object `OwnedHandle` (immune to numeric PID recycling
  while open); non-reaping observation queries `WaitForSingleObject(handle, 0)`
  + `GetExitCodeProcess`, and repeated teardown calls return the sticky first
  `TeardownOutcome` with zero new termination calls or queries.

On restart, upstream `stdin` EOF, supported inbound graceful termination
signals (`SIGINT`/`SIGTERM`/`SIGHUP` on Unix; inbound `Ctrl-C`/`Ctrl-Break` on
Windows), failed replacement, or unexpected leader exit, the proxy SHALL
execute a single bounded teardown under `--shutdown-timeout-ms` (minimum `100`
ms), preserving a reserved **20% final post-kill confirmation window** so
earlier phases never starve confirmation:
- On Unix, partition the budget as **40% graceful `stdin` close / 40% `SIGTERM`
  / 20% reserved post-`SIGKILL` reap window**: close child `stdin` (when open,
  up to 40%), send `SIGTERM` to `-pgid` (up to 40%), then issue `SIGKILL` to
  `-pgid` while `AnchoredActive` (including when the leader exited early before
  an in-group descendant), and immediately revoke signal authority
  (`RetiredReapOnly`).
- On Windows, use handle-only teardown with **zero outbound
  `GenerateConsoleCtrlEvent`** calls, partitioning the single budget as **up to
  80% graceful `stdin`-close wait / 20% reserved post-`TerminateJobObject`
  leader wait and Job-empty confirmation window**: close child `stdin` (when
  open) and poll `WaitForSingleObject(process_handle, 0)` non-reapingly until
  leader exit or the graceful deadline, then call `TerminateJobObject` once via
  the private owned Job handle while `AnchoredActive` (including when the
  leader exited early before an in-Job descendant), and immediately revoke
  termination authority (`RetiredReapOnly`).
- Reap/wait on the leader once within the reserved 20% window plus any unused
  earlier remainder:
  - On Unix, once reaped perform one immediate diagnostic `kill(-pgid, 0)`
    check at the reap boundary, treating only `ESRCH` as `Confirmed`.
  - On Windows, once the leader handle signals exit and transitions to `Reaped`,
    continue read-only polling of `QueryInformationJobObject(job_handle,
    JobObjectBasicAccountingInformation)` within the remaining teardown budget
    (with **zero** additional termination calls) until `ActiveProcesses == 0`
    (`Confirmed`), an OS query error (`Unconfirmed`), or budget expiry while
    `ActiveProcesses > 0` (`Unconfirmed`, distinct from success).
- On Windows, OS-forced console close or system shutdown events
  (`CTRL_CLOSE_EVENT`, `CTRL_SHUTDOWN_EVENT`) trigger best-effort early
  shutdown notification if delivered, with asynchronous kernel
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (on close of the proxy's last private
  Job handle, for Job-contained members only) serving as the backstop if
  Windows terminates the proxy early — with no claim of synchronous exit
  completion, graceful drain, or exit-`124` reporting under OS-forced
  termination (full graceful drain and exit-`124` guarantees apply to inbound
  upstream `stdin` EOF, `Ctrl-C`, and `Ctrl-Break`).

Managed handles' `Drop` backstop MAY issue unconditional termination only in
`AnchoredActive` (immediately revoking authority); in `RetiredReapOnly` `Drop`
MUST emit zero new explicit signals/terminations (allowing at most a
non-blocking reap poll before releasing OS handles); in `Reaped` `Drop` emits
zero signals or probes. If teardown of any owned child or build cannot be
confirmed, the proxy MUST log the diagnostic ID to `stderr` and enter
**terminal** `TeardownUnconfirmed` (never ordinary `Stopped`, tracked
separately from any still-running positively owned live child when the failure
came from a build): the remembered diagnostic ID MUST NEVER be re-signalled or
re-probed, `TeardownUnconfirmed` MUST NEVER transition back to `Stopped`, no
subsequent `--build-with`, child spawn, or auto-respawn may occur
(`restart_server` returns `isError: true`, `teardownUnconfirmed: true`, and
accurate `backend.running`; non-restart requests continue against a positively
owned live child or fail with `-32000` if no child is running), and proxy
shutdown MUST cleanly tear down any positively owned live child and exit `124`
without sending any stale signal. On unexpected mid-session child crash, the
proxy SHALL drain buffered complete child `stdout` replies, perform
identity-anchored group/job teardown while the crashed leader remains anchored,
synthesize JSON-RPC `-32000` errors for unanswered in-flight requests,
transition to `Stopped` (if teardown confirmed) or terminal
`TeardownUnconfirmed` (if not), remain alive, and allow recovery via
`restart_server` only from `Stopped` without automatic restart loops.

#### Scenario: Unexpected child crash drains replies, cleans up anchored group or job, and survives
- **WHEN** the child process exits unexpectedly while a client `tools/call` is
  in flight
- **THEN** the proxy drains any buffered complete replies, terminates any
  remaining in-group or in-job descendants while anchored, reaps the leader,
  confirms zero surviving processes, synthesizes JSON-RPC `-32000` errors for
  still-pending requests, enters `Stopped`, and allows a subsequent
  `restart_server` call to recover cleanly

#### Scenario: Unresponsive child killed while anchored and reaped cleanly within reserved window
- **WHEN** a child ignores `stdin` EOF and graceful termination during restart
  or proxy shutdown
- **THEN** graceful phases consume at most 80% of `--shutdown-timeout-ms`, the
  proxy issues `SIGKILL` to `-pgid` (Unix) or `TerminateJobObject` (Windows)
  while anchored, reaps/waits on the leader within the reserved 20% final
  window, confirms zero surviving processes within the budget, transitions to
  clean `Stopped` / promotes the replacement (not `TeardownUnconfirmed`), and
  sends zero termination calls after revoking authority

#### Scenario: Benign leader-exits-first child or build still terminates in-group or in-job grandchild while anchored
- **WHEN** a wrapped child (or `--build-with` shell) spawns a benign sleeping
  grandchild and the leader exits immediately
- **THEN** the proxy observes leader exit without releasing ownership,
  terminates the process group (Unix) or Job Object (Windows) while anchored,
  reaps the leader, confirms zero remaining processes within the remaining
  budget (polling read-only `ActiveProcesses == 0` on Windows with zero extra
  termination calls), verifies grandchild termination, and sends zero
  termination calls after revoking authority

#### Scenario: Windows post-create or resume setup fault rolls back under bounded budget
- **WHEN** on Windows a post-`CreateProcessW` setup or `ResumeThread` step
  fails after atomic Job association
- **THEN** the immediately owned `ManagedGroupHandle` executes bounded teardown
  under `teardown_timeout`, returning `ProcessSpawn` when Job-empty cleanup is
  confirmed or propagating `TeardownUnconfirmed` if cleanup times out

#### Scenario: Cooperative cancellation vs abrupt future drop during Windows launch rollback
- **WHEN** on Windows either (a) `shutdown_rx` signals cooperative shutdown
  while a restart or build spawn is completing setup, or (b) an external
  library caller abruptly drops an in-flight `spawn_child_process` /
  `finalize_spawned_or_teardown` future mid-rollback
- **THEN** in (a) the coordinator cooperatively completes bounded teardown to a
  deterministic `Confirmed` or `TeardownUnconfirmed` (exit `124`) outcome, and
  in (b) `ManagedGroupHandle::drop` issues state-gated `TerminateJobObject` and
  closes the private Job handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` backstop,
  without claiming synchronous exit proof) and native Windows tests
  independently observe the in-Job child and grandchild exiting

#### Scenario: Windows enclosing Job compatibility and fail-closed refusal on incompatible Job or attribute errors
- **WHEN** on Windows the proxy launches a child or `--build-with` inside (a) a
  compatible enclosing Job Object, or (b) an incompatible enclosing Job Object
  or failing `PROC_THREAD_ATTRIBUTE_JOB_LIST` / attribute-list call
- **THEN** in (a) nested Job association succeeds cleanly, and in (b) launch
  fails closed with typed `RevolverError::ProcessSpawn` refusal and zero
  fallback to uncontained or resumed execution

#### Scenario: Abrupt Windows proxy termination triggers Job-close backstop for independently observed in-Job grandchild
- **WHEN** on Windows a running proxy's wrapped child spawns an in-Job
  grandchild whose PID/exit is monitored independently outside the proxy, and
  the proxy process is forcibly terminated
- **THEN** closing the proxy's last private Job handle triggers kernel
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and the independently observed in-Job
  grandchild exits

#### Scenario: Windows named-pipe peer verification fails closed on mismatch
- **WHEN** on Windows a named-pipe peer-PID check observes a mismatch against
  `GetCurrentProcessId()` or explicit protected-DACL construction fails
- **THEN** pipe setup fails closed before `CreateProcessW` is invoked and zero
  stdio bytes are transmitted

#### Scenario: Concurrent launches on Windows do not inherit sibling stdio handles
- **WHEN** multiple Windows children are launched concurrently via
  `spawn_child_process` and one child closes `stdin` and exits while siblings
  remain running
- **THEN** `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` ensures no sibling inherits the
  exiting child's pipe handles, its `stdout` reaches EOF promptly without being
  pinned by siblings, and all jobs complete confirmed teardown

#### Scenario: Terminal TeardownUnconfirmed (after reap timeout or Job-empty timeout or lost anchor) emits zero signals on restart, shutdown, and Drop
- **WHEN** a teardown enters terminal `TeardownUnconfirmed` via reap timeout,
  Windows Job-empty confirmation timeout (`ActiveProcesses > 0` at deadline),
  or lost proof / simulated recycled-number handle (`Reaped`/`ECHILD`), and the
  client invokes `restart_server`, drops the handle, or shuts down the proxy
- **THEN** the proxy stays in terminal `TeardownUnconfirmed`, emits zero
  additional termination calls (including from `Drop`) and zero boundary probes
  against the remembered diagnostic ID, refuses to run `--build-with` or spawn
  a new child (`isError: true`, `teardownUnconfirmed: true`), and exits `124`
  on shutdown without stale signalling

#### Scenario: Unconfirmed build teardown preserves positively owned live server accurately
- **WHEN** a `--build-with` teardown enters terminal `TeardownUnconfirmed`
  while the existing child server is still running
- **THEN** `restart_server` returns `isError: true` with
  `teardownUnconfirmed: true` and `backend.running: true`, the live child
  continues serving ordinary requests, later `restart_server` calls refuse new
  builds/spawns without signalling the retired build ID, and proxy shutdown
  cleanly tears down the live child and exits `124`
