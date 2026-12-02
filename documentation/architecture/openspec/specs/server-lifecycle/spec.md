# server-lifecycle Specification

## Purpose

Defines restart tool reservation, collision guards, optional pre-restart builds, stateless runtime argument and environment override policies, serialized restart readiness and compatibility verification, and identity-anchored Unix process-group ownership and bounded teardown.

## Requirements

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
  `arguments: string[]` only when enabled and `environment` only when enabled)
  on page 1 (`cursor` absent) and passes page 2 (`cursor: "p2"`) through
  without duplicating `restart_server`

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
resolved working directory in its own process group under `--build-timeout-ms`,
with `stdin` null and `stdout`/`stderr` captured into a bounded `8 KiB` output
tail, cancellable on proxy shutdown. After every build exit (success, failure,
timeout, or cancellation), the proxy SHALL perform identity-anchored
process-group teardown (holding the build leader unreaped via non-reaping
observation until after signalling `-pgid`, then reaping once and checking
`kill(-pgid, 0) == ESRCH` at the reap boundary with no post-reap signals) so
in-group descendants do not linger. If the build exits non-zero, times out, or
fails to spawn (with confirmed teardown), the proxy MUST leave the currently
running child untouched and return `isError: true` with the status and captured
output tail. If build process-group teardown cannot be confirmed, the proxy
MUST permanently revoke the build handle's signal authority and latch terminal
`TeardownUnconfirmed` for that diagnostic build PGID **separately** from any
positively owned live child server handle: a live child continues forwarding
ordinary requests (and receives its own clean identity-anchored teardown on
proxy shutdown), `restart_server` returns `isError: true` with
`teardownUnconfirmed: true` and accurate `backend.running: true`, no further
builds or child spawns are ever permitted, no stale signal or probe is sent to
the retired build PGID, and proxy shutdown exits `124`. Note: `--build-with`
executes an operator-configured shell command (not a sandbox), and any client
on the MCP connection may trigger it and receive the bounded `8 KiB` output
tail, so operators must keep secrets out of build output/arguments and choose
the build environment accordingly.

#### Scenario: Failed build preserves running child
- **WHEN** `--build-with` exits with status `1` during `restart_server`
- **THEN** the build process group is swept cleanly, the existing child
  process remains running with the same PID, and `restart_server` returns
  `isError: true` with `build.exitCode: 1`, `backend.restarted: false`, and
  the build output tail

#### Scenario: Hung build times out and leaves live child untouched
- **WHEN** `--build-with` exceeds `--build-timeout-ms`
- **THEN** the proxy terminates and sweeps the build process group, leaves the
  existing child running untouched, and returns `isError: true` reporting the
  build timeout

#### Scenario: Successful build precedes child restart
- **WHEN** `--build-with` exits with status `0` during `restart_server`
- **THEN** the proxy confirms build process-group cleanup, proceeds to tear
  down and respawn the child, and returns `isError: false` with
  `build.ran: true`, `build.exitCode: 0`, and `backend.restarted: true`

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
  executable path directly with `arguments` (no shell interpolation on
  supported Linux and macOS platforms).
- When `--arguments-regex <PATTERN>` is set, the proxy SHALL enforce a
  categorical token pre-check before joining — rejecting any empty token `""`,
  any ASCII control byte (`0x00..=0x1F`, `0x7F`), or any ASCII whitespace
  (`0x20`, `\t`, `\v`, `\f`) inside a token so `arguments.join(" ")` is
  strictly injective with the executed `argv` shape on Unix — and then match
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
- **WHEN** `--arguments-regex '^--log-level\s+.*$'` is configured and a client
  calls `restart_server` with `arguments: ["--log-level", "debug\n--evil"]`
- **THEN** the categorical control-byte check rejects `0x0A` before regex
  matching, the running child is untouched, and `restart_server` returns
  `isError: true`

### Requirement: Child Environment Inheritance, Assignments, and Runtime Overrides
The proxy SHALL construct the child server's environment using Cistella-style
acceptances and assignments while leaving `--build-with` on the proxy's ambient
environment:
- When neither `--clear-environment` nor `--inherit-envvar` is specified, the
  child base environment SHALL inherit the proxy's ambient environment.
- When `--clear-environment` or one or more `--inherit-envvar <NAME>` flags are
  specified, the child SHALL start from an empty environment and inherit only
  the explicitly named ambient variables (when present).
- Startup `--assign-envvar <NAME>=<VALUE>` entries SHALL be overlaid onto the
  child base environment on startup and every restart (not constrained by
  `--envvar-regex`).
- Runtime `environment` on `restart_server` SHALL be disabled by default and
  enabled only when `--envvar-regex <PATTERN>` or `--allow-envvar-assignment`
  is configured. When disabled, any `restart_server` call supplying
  `environment` SHALL return `isError: true` while leaving the live child
  untouched.
- When enabled and `environment` is omitted, the child SHALL be launched with
  only the startup base environment plus `--assign-envvar` defaults (stateless;
  no sticky overrides across restarts).
- When enabled and `environment` (a JSON object mapping variable names to
  string values or `null`) is supplied, every key MUST be a valid POSIX
  env-var name and (if `--envvar-regex` is set) MUST match the full-match regex
  (`\A(?:<PATTERN>)\z`, `multi_line(false)`, `dot_matches_new_line(false)`),
  and string values MUST NOT contain NUL or control characters (except tab).
  String values assign/override the variable and `null` removes/unsets an
  inherited or assigned variable for that launch only. Validation failure MUST
  return `isError: true` and leave the running child untouched. Runtime child
  `PATH` overrides MUST NOT change which primary executable is launched (the
  primary executable path is pinned at startup from operator-owned inputs).
  Note: variable name validation restricts which names may be modified, not the
  runtime behavior of an allowed variable value (e.g., loader/interpreter vars
  or downstream subcommand lookup) or executable.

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
JSON summary in the tool result.

#### Scenario: Successful restart reports full-inventory tool delta and emits notifications
- **WHEN** `restart_server` succeeds and the replacement's enumerated child
  tools change from `[alpha, beta]` to `[alpha, gamma]` with
  `--notify-list-changed auto`
- **THEN** the proxy emits `notifications/tools/list_changed` (and
  `resources/list_changed` / `prompts/list_changed` if advertised by the child)
  and returns JSON containing `ok: true`, `baselineAvailable: true`,
  `toolsAdded: ["gamma"]`, `toolsRemoved: ["beta"]`, `toolCount: 2`, and
  resolved `arguments`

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

### Requirement: Identity-Anchored Process-Group Ownership, Bounded Teardown, and Crash Resilience
The proxy SHALL manage teardown for every owned child server and `--build-with`
process group (`process_group(0)` on Linux and macOS -> `pgid == leader_pid`),
covering the direct process and all descendants remaining in that process group
(excluding descendants that explicitly detach via `setsid()`/`setpgid()`, which
require outer container/cgroup confinement; Landlock alone does not track or
reclaim detached descendants). Each managed handle MUST track explicit signal
authority separately from reap state (`AnchoredActive` -> `RetiredReapOnly` /
`Reaped`): the proxy holds the direct group leader unreaped (observing exit
exclusively and non-reapingly via `WNOWAIT`, with no competing background
reaper) as the durable PGID identity anchor while `AnchoredActive`, MUST
permanently revoke signal authority upon final `SIGKILL`/retirement, reap
timeout, `ECHILD`/lost proof, or reaping, and MUST NEVER send any signal to
`-pgid` once signal authority is revoked (including during escalation,
crash/build cleanup, shutdown, and `Drop`). On restart, upstream `stdin` EOF,
`SIGINT`/`SIGTERM`/`SIGHUP`, failed replacement, or unexpected leader exit, the
proxy SHALL execute a single bounded teardown under `--shutdown-timeout-ms`
(minimum `100` ms), partitioned as **40% graceful `stdin` close / 40% `SIGTERM`
/ 20% reserved post-`SIGKILL` reap window** so earlier phases never starve the
final reap: close child `stdin` (when open, up to 40%), escalate `SIGTERM`
(up to 40%) then `SIGKILL` to `-pgid` while `AnchoredActive` (including when
the leader exited early before an in-group descendant), immediately revoke
signal authority, reap `leader_pid` once within the reserved 20% window plus
any unused earlier remainder, and if reaped perform one immediate diagnostic
`kill(-pgid, 0)` check at the reap boundary — treating only `ESRCH` as
confirmed and treating `0`, `EPERM`, other errors, `ECHILD`, or reap timeout
as unconfirmed. Managed handles' `Drop` backstop MAY send `SIGKILL` to `-pgid`
only in `AnchoredActive` (immediately revoking signal authority); in
`RetiredReapOnly` (such as after a reap timeout) `Drop` MUST emit zero signals
and MAY at most attempt a non-blocking reap-only `waitpid(WNOHANG)`; in
`Reaped` `Drop` is a no-op. If teardown of any owned child or build process
group cannot be confirmed, the proxy MUST log the diagnostic PID/PGID to
`stderr` and enter **terminal** `TeardownUnconfirmed` (never ordinary
`Stopped`, tracked separately from any still-running positively owned live
child when the failure came from a build): the remembered numeric PGID is
diagnostic only and MUST NEVER be re-signalled or re-probed,
`TeardownUnconfirmed` MUST NEVER transition back to `Stopped`, no subsequent
`--build-with`, child spawn, or auto-respawn may occur (`restart_server`
returns `isError: true`, `teardownUnconfirmed: true`, and accurate
`backend.running`; non-restart requests continue against a positively owned
live child or fail with `-32000` if no child is running), and proxy shutdown
MUST cleanly tear down any positively owned live child and exit `124` without
sending any stale signal. On unexpected mid-session child crash, the proxy
SHALL drain buffered complete child `stdout` replies, perform identity-anchored
group teardown while the crashed leader remains unreaped, synthesize JSON-RPC
`-32000` errors for unanswered in-flight requests, transition to `Stopped` (if
teardown confirmed) or terminal `TeardownUnconfirmed` (if not), remain alive,
and allow recovery via `restart_server` only from `Stopped` without automatic
restart loops.

#### Scenario: Unexpected child crash drains replies, cleans up anchored group, and survives
- **WHEN** the child process exits unexpectedly while a client `tools/call` is
  in flight
- **THEN** the proxy drains any buffered complete replies, terminates any
  remaining in-group descendants while the crashed leader remains unreaped as
  the PGID anchor, reaps the leader, confirms `ESRCH`, synthesizes JSON-RPC
  `-32000` errors for still-pending requests, enters `Stopped`, and allows a
  subsequent `restart_server` call to recover cleanly

#### Scenario: Unresponsive child killed while anchored and reaped cleanly within reserved window
- **WHEN** a child ignores `stdin` EOF and `SIGTERM` during restart or proxy
  shutdown
- **THEN** graceful and `SIGTERM` waits consume at most 80% of
  `--shutdown-timeout-ms`, the proxy sends `SIGKILL` to `-pgid` while the
  leader is still unreaped, reaps the leader within the reserved 20% final
  window, confirms `ESRCH` at the reap boundary, transitions to clean
  `Stopped` / promotes the replacement (not `TeardownUnconfirmed`), and sends
  zero signals after reaping

#### Scenario: Benign leader-exits-first child or build still terminates in-group grandchild while anchored
- **WHEN** a wrapped child (or `--build-with` shell) spawns a benign sleeping
  in-group grandchild and the leader exits immediately
- **THEN** the proxy observes leader exit non-reapingly, sends `SIGKILL` to
  `-pgid` while the zombie leader pins the PGID, reaps the leader, confirms
  `ESRCH` and grandchild termination, and sends zero signals after reaping

#### Scenario: Terminal TeardownUnconfirmed (after reap timeout or lost anchor) emits zero signals on restart, shutdown, and Drop
- **WHEN** a teardown enters terminal `TeardownUnconfirmed` via reap timeout
  (handle retired to `RetiredReapOnly` with leader still unreaped) or via
  lost proof / simulated recycled-number handle (`Reaped`/`ECHILD`), and the
  client invokes `restart_server`, drops the handle, or shuts down the proxy
- **THEN** the proxy stays in terminal `TeardownUnconfirmed`, emits zero
  `SIGTERM`/`SIGKILL` signals (including from `Drop`) and zero `kill(-pgid, 0)`
  probes against the remembered numeric PGID, refuses to run `--build-with` or
  spawn a new child (`isError: true`, `teardownUnconfirmed: true`), and exits
  `124` on shutdown without stale signalling

#### Scenario: Unconfirmed build teardown preserves positively owned live server accurately
- **WHEN** a `--build-with` teardown enters terminal `TeardownUnconfirmed`
  while the existing child server is still running
- **THEN** `restart_server` returns `isError: true` with
  `teardownUnconfirmed: true` and `backend.running: true`, the live child
  continues serving ordinary requests, later `restart_server` calls refuse new
  builds/spawns without signalling the retired build PGID, and proxy shutdown
  cleanly tears down the live child and exits `124`
