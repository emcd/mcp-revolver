## MODIFIED Requirements

### Requirement: Restart Tool Reservation, Invalidation, Collision Guard, and Paginated Injection
The proxy SHALL reserve its restart tool name (`restart_server` by default, or
`--tool-name <NAME>`) only after establishing the child's complete tool
inventory via internal paginated `tools/list` enumeration (following opaque
`nextCursor` tokens up to `64` pages / `4096` tools and rejecting repeated
cursors) under `--startup-timeout-ms`, before intercepting any `tools/call` for
that name (treating `-32601 Method not found` or missing `tools` capability as
an empty child tool set).
- If any enumerated page exposes a child tool named `tool_name`, the proxy
  MUST NOT shadow or intercept it and SHALL return JSON-RPC `-32603` naming
  the collision and advising `--tool-name`.
- If complete inventory cannot be established (timeout, pagination cap
  exceeded, cursor cycle, or unexpected error), the proxy MUST refuse to claim
  or intercept `tool_name` (`-32603` on `tools/list` or `tools/call`, or
  `isError: true` on restart promotion).
- Within a single running generation, the proxy SHALL track a monotonic
  `tool_inventory_epoch` incremented on every child generation change and on
  every incoming child `notifications/tools/list_changed` (even when
  `ToolReservation` is already `Unverified`). A `Reserved` claim SHALL be
  invalidated immediately to `Unverified` on `notifications/tools/list_changed`
  and immediately to `Collision` if any observed client `tools/list` response
  page contains a tool named `tool_name`. Every internal paginated scan MUST
  snapshot `tool_inventory_epoch` at start and MUST discard its result (never
  authorizing promotion, `Reserved`, page-1 injection, or interception) if the
  epoch changed while the scan was in flight (such as a `list_changed` notice
  arriving between page reads); the proxy SHALL retry from page 1 within the
  same original `--startup-timeout-ms` deadline (up to a bounded retry cap) or
  leave state `Unverified` and refuse with `-32603` / `isError: true`. Before
  intercepting any `tools/call(tool_name)` or injecting on page-1 `tools/list`
  while `Unverified`, the proxy MUST complete an un-invalidated paginated
  revalidation under `--startup-timeout-ms`. (Backends adding tools dynamically
  within a generation are expected to emit `notifications/tools/list_changed`;
  non-compliant backends are still caught on the next observed `tools/list`.)
- When `tool_name` is reserved, the proxy SHALL inject the restart tool
  descriptor into `tools/list` responses **only** when the request's
  `params.cursor` is absent or `null` (page 1), preventing duplicate injection
  across paginated `tools/list` responses.

#### Scenario: Restart tool injected once on page 1 of paginated `tools/list`
- **WHEN** the child's `tools/list` spans two pages (`page 1` with
  `nextCursor: "p2"` and `page 2` without `nextCursor`) with no collision
- **THEN** the proxy injects `restart_server` (with optional `reason`, plus
  `arguments: string[]` only when enabled, `environment` only when enabled, and
  `directory: string` only when enabled) on page 1 (`cursor` absent) and passes
  page 2 (`cursor: "p2"`) through without duplicating `restart_server`

#### Scenario: Collision on a later page blocks interception even before client `tools/list`
- **WHEN** the child exposes a tool named `restart_server` on page 2 of
  `tools/list` and the client invokes `tools/call` for `restart_server` before
  ever calling `tools/list`
- **THEN** the proxy enumerates all pages before intercepting, detects the
  page-2 collision, refuses to intercept, and returns JSON-RPC `-32603`
  advising `--tool-name`

#### Scenario: In-generation `notifications/tools/list_changed` forces revalidation before interception
- **WHEN** a running child initially had no collision, later emits
  `notifications/tools/list_changed` after dynamically adding a tool named
  `restart_server`, and the client immediately invokes `tools/call` for
  `restart_server` without first calling `tools/list`
- **THEN** the proxy invalidates its reservation on `list_changed`, revalidates
  full paginated `tools/list` before intercepting, detects the new collision,
  and returns JSON-RPC `-32603` instead of hijacking the child's tool

#### Scenario: `notifications/tools/list_changed` arriving between pages discards stale scan
- **WHEN** an internal paginated scan is already in flight (state `Unverified`)
  and the child emits `notifications/tools/list_changed` between page 1 and
  page 2 after adding a colliding tool named `restart_server` on page 1
- **THEN** the epoch check detects the mid-scan invalidation, discards the
  stale scan instead of publishing `Reserved`, retries from page 1 within the
  same `--startup-timeout-ms` deadline (or refuses if exhausted), observes the
  collision on the fresh scan, and refuses promotion/injection/interception

#### Scenario: Unverifiable pagination refuses restart tool reservation
- **WHEN** the child's `tools/list` loops on a repeated `nextCursor` or
  exceeds the `64`-page / `4096`-tool cap
- **THEN** the proxy refuses to reserve or intercept `restart_server` and
  returns an explicit error (`-32603` / `isError: true`) explaining that the
  tool inventory could not be verified

#### Scenario: Tool list remains available when child is stopped
- **WHEN** the child process has crashed or failed to start and the client
  calls `tools/list`
- **THEN** the proxy still returns a valid `tools/list` result containing the
  injected restart tool so the client can trigger recovery

### Requirement: Optional Pre-Restart Build Command
The proxy SHALL execute `--build-with <COMMAND>` (when configured) in the
validated effective working directory for that restart (the validated runtime
`directory` override when provided, or the resolved startup `-C`/`--cd`/`--cwd`
when omitted) in its own OS process isolation unit (Unix process group via
`/bin/sh -c`; Windows private, non-inheritable Win32 Job Object with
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
exits `124`. On Windows, when `--build-with` is configured, the proxy MUST
verify before launching `cmd.exe` (both at startup for `-C`/`--cd`/`--cwd` and
in the `validation` phase for any runtime `directory`) that the canonicalized
effective directory translates safely and exactly to a `cmd.exe`-compatible
standard local drive path (no UNC paths, `< 248` UTF-16 code units, no
`.`/`..` components, no trailing space/dot components, no reserved DOS device
names, and canonical round-trip equality); if not, the proxy MUST fail closed
before invoking `cmd.exe` and without stopping the live child rather than
allowing `cmd.exe` to fall back to `%SystemRoot%`. Note: `--build-with`
executes an operator-configured shell command (not a sandbox), and any client
on the MCP connection may trigger it and receive the bounded `8 KiB` output
tail, so operators must keep secrets out of build output/arguments and choose
the build environment accordingly.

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

#### Scenario: Successful build precedes child restart in effective directory
- **WHEN** `--build-with` exits with status `0` during `restart_server` (with
  or without a validated runtime `directory` override)
- **THEN** `--build-with` executes with the effective directory as its working
  directory, the proxy confirms build cleanup, validates the effective child
  executable, proceeds to tear down and respawn the child in that same
  effective directory, and returns `isError: false` with `build.ran: true`,
  `build.exitCode: 0`, and `backend.restarted: true`

### Requirement: Serialized Restart Sequence, Readiness Gate, Tool Diff, and Notifications
The proxy SHALL serialize restart operations so an overlapping `restart_server`
call while a restart is already in progress returns `isError: true` immediately
without corrupting lifecycle state. On restart, the proxy SHALL fail any
in-flight client requests against the old child with JSON-RPC error `-32000`,
perform verified bounded teardown of the old child process group, spawn the
new child, and execute readiness verification under `--startup-timeout-ms`
(cancellable on proxy shutdown):
- Stateful sessions: replay cached `initialize`, verify matching negotiated
  `protocolVersion` and non-regression of all previously advertised top-level
  capabilities and enabled boolean sub-flags, and replay
  `notifications/initialized`.
- Stateless sessions: re-probe cached `server/discover` and verify a valid
  SEP-2575 `result` whose `supportedVersions` is a superset of the full initial
  advertised `supportedVersions` set (regardless of any preferred version in
  the probe request's `_meta`) and whose effective capabilities retain all
  previously advertised top-level capabilities and enabled boolean sub-flags.
- Enumerate the replacement child's complete paginated `tools/list` and verify
  no `tool_name` collision.
If spawn, readiness/compatibility verification, or tool enumeration fails after
the old child is stopped, the proxy MUST tear down the failed replacement's
process group, transition to `Stopped` only if teardown is confirmed (otherwise
`TeardownUnconfirmed`), release the restart lock, and return `isError: true`
with `ok: false`, `backend: { restarted: false, running: false }`, and the
failing phase. On success, the proxy SHALL compute `toolsAdded`,
`toolsRemoved`, `toolCount`, and `baselineAvailable` over the full enumerated
child tool-name set (excluding the restart tool), emit `list_changed`
notifications according to `--notify-list-changed`, and return a structured
JSON summary in the tool result including resolved `arguments` and resolved
`directory`.

#### Scenario: Successful restart reports full-inventory tool delta, resolved directory, and emits notifications
- **WHEN** `restart_server` succeeds and the replacement's enumerated child
  tools change from `[alpha, beta]` to `[alpha, gamma]` with
  `--notify-list-changed auto`
- **THEN** the proxy emits `notifications/tools/list_changed` (and
  `resources/list_changed` / `prompts/list_changed` if advertised by the child)
  and returns JSON containing `ok: true`, `baselineAvailable: true`,
  `toolsAdded: ["gamma"]`, `toolsRemoved: ["beta"]`, `toolCount: 2`,
  resolved `arguments`, and resolved `directory`

#### Scenario: Silent replacement child times out and transitions cleanly to Stopped
- **WHEN** the old child is stopped during `restart_server` and the
  replacement child never responds to replayed `initialize` within
  `--startup-timeout-ms`
- **THEN** the proxy terminates and reaps the wedged replacement process group,
  transitions child state to `Stopped`, releases the restart lock, and returns
  `isError: true` with `backend.running: false` so a later `restart_server`
  can recover

#### Scenario: Notification suppression via `--notify-list-changed never`
- **WHEN** `--notify-list-changed never` is configured and `restart_server`
  succeeds
- **THEN** no `notifications/*/list_changed` notifications are emitted while the
  `restart_server` tool result still reports `toolsAdded` and `toolsRemoved`

#### Scenario: Concurrent restart rejected cleanly
- **WHEN** a second `restart_server` call arrives while a restart is in progress
- **THEN** the second call immediately returns `isError: true` stating a
  restart is already in progress

## ADDED Requirements

### Requirement: Stateless Runtime Working Directory Override and Canonical Constraint Enforcement
The proxy SHALL keep runtime `directory` on the restart tool disabled by
default and enable it only when `--allow-cd` or at least one
`--cd-constraint <PATH>` is configured:
- When disabled, any `restart_server` call supplying a non-null `directory`
  SHALL fail in the `validation` phase (`isError: true`, explaining that
  runtime `directory` requires `--allow-cd` or `--cd-constraint`) before
  running `--build-with` or touching the live child.
- When enabled and `directory` is omitted or `null`, the proxy SHALL use the
  resolved startup working directory (`-C`/`--cd`/`--cwd`) for both
  `--build-with` and the child (stateless; no sticky directory state across
  restarts, and omitting `directory` is permitted even when the startup working
  directory lies outside `--cd-constraint`).
- When enabled and `directory` (`string`) is supplied, the proxy SHALL validate
  it in the `validation` phase before running `--build-with` or touching the
  live child:
  - Reject empty strings, NUL (`0x00`) bytes, and (on Windows) ambiguous
    drive-relative or drive-less root-relative paths (`C:foo`, `\foo`).
  - Resolve relative `directory` values against the **fixed startup working
    directory** (never against a prior restart's directory).
  - Verify the path exists and is a directory, canonicalize it via
    `std::fs::canonicalize`, and when `--cd-constraint` roots are configured,
    require the canonicalized target to satisfy `Path::starts_with` against at
    least one canonicalized constraint root (disjunction), preventing `..`
    traversal and symlink escapes.
  - On Windows, distinguish native PE child `cwd` support from `--build-with`
    (`cmd.exe`) shell `cwd` support:
    - When `--build-with` is configured, require the canonicalized effective
      directory to translate safely and exactly to a `cmd.exe`-compatible
      standard local drive path (local `\\?\X:\...` -> `X:\...`, `< 248` UTF-16
      code units, no `.`/`..` or trailing space/dot components, no reserved DOS
      device names, and `fs::canonicalize` round-trip equality); otherwise
      reject fail-closed in the `validation` phase (`isError: true`, live child
      untouched, `--build-with` not invoked).
    - When `--build-with` is not configured, use the safely de-verbatimized
      standard drive path when available and retain the canonical verbatim path
      for native PE `CreateProcessW` launches otherwise.
- After any `--build-with` succeeds and **before** stopping the live child:
  - If `<command>` was an explicit relative path containing a path separator
    (for example `./target/debug/my-server`), the proxy SHALL retain the
    startup-selected path when `directory` is omitted or `null`, or re-resolve
    `<command>` against the validated `directory` when an explicit runtime
    `directory` override is supplied, and in **both** cases SHALL
    preflight-validate that selected path under platform executable checks
    (Unix magic/shebang + executable bit; Windows `.exe` + PE header) before
    tearing down the live child, failing closed with `isError: true` and
    leaving the live child untouched if missing or invalid. Operator-supplied
    parent-traversing relative `<command>` paths (such as
    `../shared/bin/server`) are permitted as operator-owned paths even when
    resolving outside the selected `directory` or `--cd-constraint` root,
    subject to the same executable validation.
  - If `<command>` was an absolute path or a bare `PATH`-resolved name, the
    proxy SHALL keep startup-pinned path selection unchanged (no re-resolution
    against `directory`, preserving existing launch-time no-shell and PE
    checks).
- Trust boundary and validation-time scope: enabling `--allow-cd` or
  `--cd-constraint` delegates initial execution-location selection to the MCP
  client and therefore opts into trusting code, configuration, build files, and
  relative script arguments loaded from allowed directories even when
  `<command>` remains startup-pinned. `--cd-constraint` constrains only the
  initial working directory at validation time (not all inputs that
  `--build-with` or the child may read, and not a TOCTOU-free filesystem
  sandbox against subsequent path or symlink mutations occurring during
  `--build-with` or before child launch).
- Raw-frame duplicate-key intake SHALL continue rejecting duplicate `directory`
  keys inside `params.arguments` fail-closed while leaving the live child
  untouched.

#### Scenario: Runtime directory rejected when disabled by default
- **WHEN** neither `--allow-cd` nor `--cd-constraint` is configured and a
  client calls `restart_server` with `directory: "/tmp"`
- **THEN** validation fails before `--build-with` or teardown, the running
  child is untouched, and `restart_server` returns `isError: true`

#### Scenario: Omitting directory reverts statelessly to startup working directory
- **WHEN** `--allow-cd` is enabled, the client restarts once with
  `directory: "../wt2"`, and later calls `restart_server` with `{}`
- **THEN** the first restart runs in `../wt2` (relative to startup `cwd`) and
  the second restart reverts to the startup `-C`/`--cd`/`--cwd` directory

#### Scenario: Relative runtime directory resolves against fixed startup working directory
- **WHEN** the proxy starts at `-C /work/repo --cd-constraint /work` and the
  client calls `restart_server` with `directory: "../wt2"` twice in succession
- **THEN** both restarts resolve `../wt2` against `/work/repo` (yielding
  `/work/wt2` both times rather than chaining relative paths across restarts)

#### Scenario: Symlink and parent-traversal escapes are rejected before build or teardown
- **WHEN** `--cd-constraint /work/allowed` is configured and a client calls
  `restart_server` with `directory: "../outside"` or with a symlink inside
  `/work/allowed` whose target resolves outside `/work/allowed`
- **THEN** canonicalized containment check rejects the call in the `validation`
  phase, `--build-with` does not run, the running child is untouched, and
  `restart_server` returns `isError: true`

#### Scenario: Repeatable `--cd-constraint` permits disjunction across multiple roots
- **WHEN** `--cd-constraint /work/root-a --cd-constraint /work/root-b` is
  configured and a client calls `restart_server` with a directory under
  `/work/root-b`
- **THEN** validation succeeds and the replacement child runs in the requested
  directory under `/work/root-b`

#### Scenario: Explicit relative command re-resolves against runtime directory after build
- **WHEN** the proxy starts with
  `-C /work/main --cd-constraint /work --build-with '<build>' -- ./bin/server`
  and the client calls `restart_server` with `directory: "../wt2"` where
  `<build>` produces `/work/wt2/bin/server`
- **THEN** `<build>` runs with working directory `/work/wt2`, the proxy
  resolves and validates `/work/wt2/bin/server` after the build succeeds, tears
  down the old child, spawns `/work/wt2/bin/server` in `/work/wt2`, and echoes
  `/work/wt2` in `directory`

#### Scenario: Invalidated startup-relative command preserves live child identically for omitted, null, and explicit startup directory
- **WHEN** the proxy starts with `-C /work/main --allow-cd --build-with '<build>' -- ./bin/server`,
  `<build>` exits `0` after removing or invalidating `/work/main/bin/server`,
  and the client calls `restart_server` with `directory` omitted, with
  `directory: null`, or with `directory: "/work/main"`
- **THEN** in all three cases post-build preflight detects the invalid relative
  executable before teardown, returns `isError: true` with
  `backend.running: true`, and leaves the live child running with the same PID

#### Scenario: Missing relative command in runtime directory preserves live child
- **WHEN** the proxy starts with `-C /work/main --allow-cd -- ./bin/server` and
  the client calls `restart_server` with `directory: "../empty-dir"` containing
  no `./bin/server`
- **THEN** pre-teardown executable validation fails with `isError: true`,
  `backend.running: true`, and the existing child remains running with the same
  PID

#### Scenario: Bare PATH-resolved command stays startup-pinned across runtime directory switch
- **WHEN** the proxy starts with bare command `python3` (or `python.exe` on
  Windows) and `--allow-cd` and the client calls `restart_server` with
  `directory: "../wt2"` containing a local `./python3` (or `./python.exe`)
- **THEN** the replacement child still executes the startup-pinned `python3`
  executable while running with working directory `../wt2`

#### Scenario: Unsupported Windows build working directory fails closed before running `--build-with`
- **WHEN** on Windows `--build-with` and `--allow-cd` (or `--cd-constraint`)
  are configured and a client calls `restart_server` with an existing
  directory whose canonical path cannot safely translate to an exact
  `cmd.exe`-compatible local drive path (for example an overlong `>= 248`-char
  directory path)
- **THEN** validation fails closed (`isError: true`, `phase: "validation"`),
  `--build-with` does not run, and the live child remains running with the same
  PID
