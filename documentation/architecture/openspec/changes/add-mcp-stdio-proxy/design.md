## Context

`mcp-revolver` replaces `reloaderoo` 1.1.5 across the agent fleet (Antigravity
CLI, Opencode, Muse Code, and Claude Code) for local stdio MCP server
development workflows. `reloaderoo` failed deterministically against newer MCP
SDKs because it hardcoded capability declarations and per-method SDK handlers,
and it predates the MCP 2026-07-28 SEP-2575 `server/discover` probe.

The crate is bootstrapped from `rust-project-common` 0.11.0 (Rust edition 2024,
MSRV 1.98, library + executable shape). All shared CI gates are hermetic
(`linux`/`macos` x `x86_64`/`arm64`), and public-contract testing under
`tests/unit/` and `tests/integration/` is required by project standards.

## Goals / Non-Goals

**Goals:**
- Relay arbitrary JSON-RPC 2.0 newline-delimited stdio traffic between an MCP
  client and a child MCP server without coupling to a specific MCP SDK or
  protocol version.
- Support both SEP-2575 `server/discover`-first clients (Antigravity) and
  legacy `initialize`-first clients (Opencode, Muse Code, Claude Code),
  regardless of whether the wrapped child speaks SEP-2575 or legacy MCP
  (including `rmcp` 1.x servers that exit on `server/discover`).
- Inject a `restart_server` tool (configurable name, reserved only after
  verified full child tool inventory including paginated `tools/list`) that
  optionally builds (`--build-with`), safely restarts the child with either
  startup defaults or boundary-preserving validated stateless `arguments` /
  `environment` overrides, verifies readiness and negotiated protocol
  compatibility before promotion, diffs tools, and emits `list_changed`
  notifications.
- Survive unexpected child crashes without hanging in-flight client requests,
  drain buffered complete child replies before synthesizing disconnect errors,
  and enforce bounded process-group teardown for all proxy-owned processes and
  in-group descendants (children, in-group grandchildren, and build
  subprocesses) with observable failure reporting whenever teardown cannot be
  confirmed and bounded I/O buffering throughout.
- Keep `stdout` strictly pure JSON-RPC frames; isolate all proxy diagnostics
  and build output away from `stdout`.

**Non-Goals:**
- One-shot `inspect` CLI subcommands (`reloaderoo inspect` mode).
- Automatic crash-recovery restart loops (`--auto-restart`, tracked in
  `mcp-revolver:todos/proxy/1`).
- Dedicated shell-lexed `--arguments-prefix` CLI option (tracked in
  `mcp-revolver:todos/cli/1`).
- Runtime working-directory overrides (`--allow-cd` and `--cd-constraint`,
  tracked in `mcp-revolver:todos/cli/2`).
- HTTP/SSE transports (stdio only).

## Decisions

### 1. Raw JSON-RPC 2.0 Stdio Relay (No MCP SDK Dependency)

**Decision:** Implement the proxy directly over newline-delimited JSON-RPC 2.0
using `tokio` and `serde_json`, with no dependency on `rmcp` or any other MCP
SDK.

**Rationale:** A transparent proxy only inspects five JSON-RPC methods
(`server/discover`, `initialize`, `notifications/initialized`, `tools/list`,
`tools/call`). Everything else — resources, prompts, completions, sampling,
elicitation, `_meta`, `progressToken`, `notifications/cancelled`, bidirectional
server-to-client requests, and future MCP methods — passes through verbatim as
`serde_json::Value` / raw JSON frames. This eliminates the entire class of
schema-drift breakage that killed `reloaderoo`.

**Alternatives considered:** Using `rmcp` 3.x on both client and server sides.
Rejected because bridging mixed-era clients and children (e.g., Antigravity
probing `server/discover` against an `rmcp` 1.x child) fights the SDK's typed
handshake state machine and adds unnecessary ser/de and proc-macro overhead.

### 2. Single-Coordinator Async Event Loop with Bounded Channels

**Decision:** Run a single async coordinator (`ProxySession`) driven by
`tokio::select!` over:
- Upstream stdin reader task (bounded mpsc channel of `256` frames, max frame
  size `16 MiB`).
- Upstream stdout writer task (bounded mpsc channel of `256` frames; sole owner
  of `stdout`).
- Current child stdout reader task (max frame size `16 MiB`) and child exit
  watcher.
- OS termination signals (`SIGINT`, `SIGTERM`, `SIGHUP`).

Bounded limits and failure handling:
- **In-flight request cap (`1024` pending client requests):** If
  `pending_client` reaches `1024`, reject additional client requests
  immediately with JSON-RPC `-32000` (`Too many in-flight requests`) instead of
  growing memory unboundedly.
- **Oversized frames (`> 16 MiB`):** On upstream `stdin`, log the bound breach
  to `stderr`, tear down any owned child/build process groups, and exit
  non-zero. On child `stdout`, treat the child stream as corrupt, tear down the
  child process group, synthesize `-32000` errors for all pending client
  requests, and transition child state to `Stopped`.
- **Stalled or broken upstream `stdout`:** On broken pipe, abort forwarding
  promptly and tear down owned process groups. On shutdown, flush queued
  outbound replies under `--shutdown-timeout-ms`; if the client stalls past
  that bound, log the truncation to `stderr`, complete child teardown, and exit
  non-zero (`124`).
- **Child exit vs buffered replies:** Never truncate unread/buffered complete
  JSON-RPC replies from child `stdout` when the child process exits first.
  Drain child `stdout` to EOF (bounded by `--shutdown-timeout-ms`) and deliver
  all complete buffered responses before synthesizing `-32000` errors for any
  still-unanswered entries in `pending_client`.

**Rationale:** Centralizing protocol state (`ChildState`, `HandshakeState`,
`ToolReservation`, `PendingClientRequests`, `PendingInternalRequests`) in one
coordinator task eliminates shared mutexes, prevents stdout interleaving,
guarantees deterministic ordering around restarts, and enforces explicit
resource bounds similar to the fleet's `mcp-discover-shim.py`.

**Alternatives considered:** Shared `Arc<Mutex<State>>` across independent
reader/writer tasks. Rejected because restart transitions touch child pipes,
in-flight maps, and outbound notifications simultaneously and are far less
error-prone when serialized in a single state machine.

### 3. Adaptive SEP-2575 `server/discover` + Legacy `initialize` Bridging

**Decision:** Track session protocol mode (`Unknown`, `Stateless`, `Stateful`)
and support `--discover-mode auto|passthrough|reject` (default `auto`):
- **`reject`:** Answer any `server/discover` request immediately with JSON-RPC
  `-32601 Method not found` without forwarding to the child.
- **`passthrough`:** Forward `server/discover` to the child; if the child
  returns a `result`, merge `capabilities.tools.listChanged = true` and mark
  session `Stateless`; forward errors verbatim.
- **`auto` (default):** Forward `server/discover` to the child.
  - Child returns `result` -> ensure `capabilities.tools.listChanged = true`,
    mark child `Stateless`, return augmented response.
  - Child returns JSON-RPC `-32601` -> return `-32601` to client so it falls
    back to `initialize`.
  - Child exits/closes stdout before replying to `server/discover` (the
    `rmcp` 1.x `ExpectedInitializeRequest` crash) -> transparently respawn a
    clean child using startup defaults and return `-32601` to the client so
    the client falls back to `initialize` cleanly.
- **`initialize` + `notifications/initialized`:** Always forward the client's
  exact `initialize` request to the child, cache its `params` verbatim, augment
  `result.capabilities.tools.listChanged = true` (preserving child `serverInfo`
  unchanged), mark session `Stateful`, and cache `notifications/initialized`
  when sent. On subsequent restarts of a `Stateful` session, replay the cached
  `initialize` request (awaiting response) and cached `notifications/initialized`
  before resuming traffic.

### 4. Disjoint Internal Request IDs and Request Tracking

**Decision:** Track two separate in-flight maps:
- `pending_client`: requests arriving from upstream stdin that carry both
  `method` and `id` (mapped to original client `id` and interception tag, e.g.,
  `Initialize`, `Discover`, `ToolsList`, `Passthrough`). Client responses to
  server-initiated requests (which have `id` and `result`/`error` but no
  `method`) pass straight through without entering `pending_client`.
- `pending_internal`: proxy-originated requests to the child (`initialize`
  replay and post-restart `tools/list` snapshot), assigned string IDs
  `__mcp_revolver_internal_<seq>` verified disjoint from `pending_client`.

Responses from the child matching `pending_internal` are consumed by the proxy
and never emitted to upstream `stdout`.

### 5. Primary Executable Pinning, Stateless `arguments` Override, and Trust Scope

**Decision:**
- **Primary executable resolution pinned at startup:** Everything after
  `-- <command>` defines the operator's `command` and `default_args: Vec<String>`.
  At startup — before admitting any MCP traffic or runtime overrides — the
  proxy resolves `<command>` to an **absolute executable path**
  (`resolved_command: PathBuf`) using **only** operator-owned startup inputs:
  - Relative paths containing a path separator (`./foo`, `bin/server`) resolve
    against the operator-resolved startup `--cwd` (or startup current directory).
  - Bare command names (`cargo`, `nb-mcp`) resolve against the operator-owned
    startup search `PATH` (from the proxy's startup ambient environment, or the
    operator's startup `--assign-envvar PATH=...` if explicitly assigned),
    checking that the resolved candidate is an existing executable regular file
    and canonicalizing/anchoring it to an absolute path.
  - Missing, non-executable, or unrecognized-format targets fail fast at
    startup. Specifically on Unix (Linux and macOS), to enforce the promised
    no-shell `exec` guarantee (preventing `execvp`/`posix_spawnp` from silently
    falling back to `/bin/sh` on `ENOEXEC` for an executable plain-text file
    without a `#!` shebang, even on an absolute path):
    1. **Early startup UX check (not the launch-time guarantee):** verify the
       pinned file header starts with either a platform native executable magic
       (`\x7fELF` on Linux; Mach-O / universal binary magic on macOS) or an
       explicit `#!` shebang so misconfigured targets fail fast at startup.
    2. **Verified launch-time no-fallback primitive (the actual launch-time
       guarantee on both Linux and macOS):** launch the pinned absolute path
       using a non-searching, no-interpreter-fallback POSIX primitive —
       specifically `posix_spawn(2)` (NOT `posix_spawnp`) with
       `POSIX_SPAWN_SETPGROUP` (or direct `fork` + `setpgid(0, 0)` +
       `execve(2)`), explicitly avoiding `execvp`/`posix_spawnp` and never
       treating `std::process::Command::env_clear().envs(...)` as proof of
       `execve` semantics (which breaks on Rust's fork/`pre_exec` path). If the
       file at the pinned path is replaced between startup and restart with an
       executable plain-text file lacking `#!`, the kernel rejects launch
       directly with `ENOEXEC` and zero `/bin/sh` fallback.
  - Every initial spawn and `restart_server` spawn executes the pinned absolute
    path through this no-fallback launch primitive with the explicitly
    materialized child environment, so runtime client overrides to child `PATH`
    can **never** retarget which primary executable is launched and
    unrecognized text files can **never** silently invoke `/bin/sh`.
- **Platform scope for runtime overrides and `exec` guarantees:** Direct
  no-shell `exec`, injective `argv` token authorization, and Unix process-group
  ownership are guaranteed on the supported 0.1 platforms (**Linux and macOS**,
  `x86_64`/`arm64`). On unsupported non-Unix targets (compilation-only in 0.1;
  full Windows support is deferred to `mcp-revolver:todos/proxy/3`), the CLI
  fails closed at startup if any runtime override flag (`--allow-arguments`,
  `--arguments-regex`, `--allow-envvar-assignment`, `--envvar-regex`) is
  passed, rather than exposing Windows shell/batch/`.cmd` command-line parsers
  under Unix assumptions.
- **Mutually exclusive policy flags:** Passing both `--allow-arguments` and
  `--arguments-regex`, or both `--allow-envvar-assignment` and
  `--envvar-regex`, is rejected at startup as contradictory (enforced via
  `clap` mutual exclusion) so policy precedence is unambiguous.
- Dynamic `arguments` on `restart_server` are disabled by default (safe by
  default). They are enabled only when `--arguments-regex <PATTERN>` or
  `--allow-arguments` is passed on a supported Unix platform.
- When enabled, `restart_server` accepts an optional `arguments: string[]`
  parameter (and optional `reason: string` for logging).
  - If `arguments` is omitted, the proxy uses `default_args` (stateless /
    referentially transparent across long sessions and context compaction).
  - If `arguments` is supplied, it replaces `default_args` for that launch
    and is executed directly via `Command::new(&resolved_command).args(&args)`
    with no shell interpolation. NUL (`0x00`) bytes are rejected
    unconditionally on all arguments.
- When `--arguments-regex <PATTERN>` is configured:
  - **Categorical token-shape & control-byte pre-check (before joining):**
    Reject any individual argument that is empty (`""`), contains any ASCII
    control byte (`0x00..=0x1F` or `0x7F`, categorically banning `0x0A`/`0x0D`
    even if the operator pattern uses `\s` or `\n`), or contains any ASCII
    whitespace (`0x20`, `\t`, `\v`, `\f`). Because every admitted token is
    non-empty and whitespace-free, the mapping `argv -> argv.join(" ")` is
    strictly injective on Unix: every `0x20` byte corresponds one-to-one with
    an exact `argv` boundary, so `["--foo bar"]` cannot masquerade as
    `["--foo", "bar"]`.
  - Compile at startup with `RegexBuilder::new(&format!("\\A(?:{pattern})\\z"))`
    with `multi_line(false)` and `dot_matches_new_line(false)` (failing fast
    on invalid regex syntax).
  - Apply the token pre-check and full-match regex to every **runtime**
    `restart_server` `arguments` override **before** running `--build-with` or
    stopping the live child (symmetric with `--envvar-regex` applying to
    runtime `environment` keys only, so operator-owned startup default
    arguments remain unconstrained and least-privilege regexes never have to
    widen to cover fixed startup flags or paths with spaces).
- **Explicit trust boundary:** Pinning the primary executable and validating
  `--arguments-regex` / `--envvar-regex` restrict which primary binary is
  launched and the shape of client-supplied `argv` tokens and environment
  variable names. The operator still trusts the resolved executable itself, its
  dynamic loader/dependencies/subprocesses, and the filesystem at that path;
  approved runtime arguments or environment variables (such as `PATH` for
  subcommands spawned *by* the executable, or loader/interpreter variables) can
  still influence loading or downstream execution. Likewise, `--build-with`
  executes an operator-configured shell command (not a sandbox), and **any
  client on the MCP connection** may trigger `--build-with` and receive its
  bounded `8 KiB` output tail, so operators must keep secrets out of exposed
  arguments/logs and choose the build command and ambient environment
  accordingly. Host/container isolation (such as Podman + cgroups; note that
  Landlock alone does not track or reclaim detached descendants) provides the
  execution sandbox.

### 6. Child Environment Acceptances, Assignments, and Runtime Overrides

**Decision:** Adopt Cistella's distinction between environment acceptances
(inheritance) and assignments (injections/overrides), adapted for a local dev
proxy's ergonomics:
- **Base environment:** By default (neither `--clear-environment` nor any
  `--inherit-envvar` passed), the child inherits the proxy's ambient
  environment so standard toolchains (`PATH`, `HOME`, `CARGO_HOME`, etc.) work
  without boilerplate. Passing `--clear-environment` or one or more
  `--inherit-envvar <NAME>` flags switches the child to `Command::env_clear()`
  and accepts only the explicitly named ambient variables (when present in the
  proxy's environment).
- **Startup baseline assignments:** Repeatable `--assign-envvar <NAME>=<VALUE>`
  overlays fixed startup defaults onto the child's base environment. Startup
  validation enforces POSIX env-name grammar (`[A-Za-z_][A-Za-z0-9_]*`),
  rejects NUL/control characters in values, rejects duplicate
  `--inherit-envvar` names, and rejects collisions between `--inherit-envvar`
  and `--assign-envvar`.
- **Safe-by-default stateless runtime overrides:** Runtime `environment` on
  `restart_server` is disabled by default and enabled only when
  `--envvar-regex <PATTERN>` or `--allow-envvar-assignment` is set.
  - When enabled, `restart_server` accepts an optional `environment` JSON
    object where `"NAME": "value"` assigns a variable and `"NAME": null`
    removes/unsets an inherited or assigned variable for that launch only
    (omitting `environment` restores the startup base + `--assign-envvar`
    defaults with no sticky state).
  - When `--envvar-regex <PATTERN>` is set, compile with
    `\A(?:<PATTERN>)\z`, `multi_line(false)`, and `dot_matches_new_line(false)`
    and validate every **runtime** `environment` key (both string assignments
    and `null` deletions) before running any build or stopping the live child.
    Startup `--assign-envvar` keys remain operator-trusted baseline config and
    are not restricted by `--envvar-regex`.
- **Build isolation:** Child environment scrubbing/assignments and runtime
  `environment` overrides apply to the **child server only**; `--build-with`
  always inherits the proxy's ambient environment so hermetic child tests do
  not break builds or invalidate build caches.

### 7. Pre-Restart `--build-with` Isolation, Bounds, and `--cwd`

**Decision:**
- `--cwd <DIR>` resolves relative paths against `std::env::current_dir()` at
  startup, validates directory existence, and sets the working directory for
  both `--build-with` and the child process.
- `--build-with <COMMAND>` executes an operator-configured shell command via
  `sh -c <COMMAND>` on Unix (`cmd /C` on Windows) in its own process group
  (`process_group(0)` on Unix) with `stdin` null and `stdout`/`stderr` piped
  into a bounded tail buffer (last 8 KiB). Build output never reaches proxy
  `stdout`. Note: `--build-with` is an operator convenience hook (not a
  sandbox), and any client on the MCP connection may trigger it and receive the
  bounded `8 KiB` output tail, so operators must keep secrets out of build
  output/arguments and choose the ambient build environment accordingly.
- Build execution is bounded by `--build-timeout-ms` (default `120_000` ms) and
  cancellable on proxy shutdown (`SIGINT`/`SIGTERM`/`SIGHUP` or upstream
  `stdin` EOF). Build cleanup uses the same **identity-anchored process-group
  teardown** as child servers (Decision 8): the proxy holds the build leader
  unreaped via non-reaping observation (`waitid(..., WEXITED | WNOWAIT)`) until
  after signalling `-pgid` (`SIGTERM`/`SIGKILL` as needed) to sweep any
  in-group descendants left behind after the shell leader exits, then reaps the
  leader and checks `kill(-pgid, 0) == ESRCH` once at the reap boundary (never
  signalling `-pgid` after reaping).
- If the build exits non-zero, times out, or fails to spawn (with confirmed
  build teardown), the currently running child is left untouched and
  `restart_server` returns `isError: true` with exit/timeout status and
  captured output tail. If build teardown cannot be confirmed, the proxy
  records terminal `build_teardown_unconfirmed` (diagnostic PGID only; build
  handle's signal authority permanently revoked — never re-signalled or
  re-probed) **separately** from any positively owned live child server handle:
  - If a live child server is running, it remains positively owned (continuing
    to forward ordinary requests and receiving its own clean identity-anchored
    teardown on proxy shutdown), and `restart_server` returns `isError: true`,
    `ok: false`, `backend: { restarted: false, running: true }`, and
    `teardownUnconfirmed: true`.
  - No further `--build-with` runs or new child spawns are ever permitted for
    the remainder of the proxy session, and proxy shutdown exits `124` (after
    cleanly tearing down any positively owned live child without sending any
    stale signal to the unconfirmed build PGID).

### 8. Identity-Anchored Process-Group Ownership, Bounded Teardown, and Crash Resilience

**Decision:**
- **Owned scope (Linux and macOS):** On Unix, the proxy spawns every child
  server and every `--build-with` command as leader of a new process group
  (`process_group(0)` -> `pgid == leader_pid`). The proxy owns teardown of the
  direct child PID and all descendants that remain in that process group
  (`pgid`).
- **Explicit exception:** Descendants that explicitly detach into a new session
  or process group (`setsid()`/`setpgid()`) leave proxy ownership; confining
  and reclaiming detaching processes requires container/cgroup isolation (note
  that Landlock alone restricts filesystem/network access and does not track or
  reclaim detached descendants).
- **Exclusive identity-anchored teardown (single bounded `--shutdown-timeout-ms`
  budget, default `5000` ms, minimum `100` ms):**
  - Each managed child or build handle tracks an explicit ownership state
    machine separating **signal authority** from **reap state**:
    - `AnchoredActive`: direct leader is unreaped and exclusively owned by this
      handle (`signal_authority == true`). `SIGTERM`/`SIGKILL` to `-pgid` is
      permitted ONLY in this state.
    - `RetiredReapOnly`: signal authority is **permanently revoked**
      (`signal_authority == false`) — entered upon reap timeout (terminal
      `TeardownUnconfirmed`) or any loss of ownership proof (such as `ECHILD`).
      Zero signals (`SIGTERM`/`SIGKILL`) and zero `kill(-pgid, 0)` probes are
      ever permitted in this state; only an optional non-blocking
      `waitpid(leader_pid, WNOHANG)` reap-only check is allowed when the
      handle has not yet observed reap.
    - `Reaped`: direct leader has been reaped (`signal_authority == false`);
      zero signals and zero probes are ever permitted.
  - While in `AnchoredActive`, the kernel pins `leader_pid` (and thus
    `pgid == leader_pid`) against reuse. Exit observation during normal running
    and graceful shutdown MUST be **non-reaping** (e.g., Unix `waitid(P_PID,
    leader_pid, ..., WEXITED | WNOWAIT)` plus child `stdout` EOF), serialized
    exclusively inside the managed handle. Any `ECHILD` or lost-proof error
    immediately revokes `signal_authority` (`RetiredReapOnly`/`Reaped`) and
    transitions to terminal `TeardownUnconfirmed` without sending any further
    signals.
  - The single `--shutdown-timeout-ms` budget is partitioned deterministically
    as **40% graceful `stdin` close / 40% `SIGTERM` / 20% reserved post-`SIGKILL`
    reap window** (e.g., `2000 ms / 2000 ms / 1000 ms` at the `5000 ms`
    default; enforcing `--shutdown-timeout-ms >= 100` guarantees at least
    `20 ms` for the reserved final reap window). Unused time from an earlier
    phase may roll forward, but phases 1 and 2 MUST NEVER consume the reserved
    final 20% reap window.
  - Teardown sequence across **all** cleanup paths (restart, crash, failed
    replacement, build exit/timeout/cancel, upstream `stdin` EOF, and
    `SIGINT`/`SIGTERM`/`SIGHUP`):
    1. **Graceful phase** (up to 40% of `--shutdown-timeout-ms`, while
       `AnchoredActive`; skipped if leader already exited): close child `stdin`
       (when open) and observe non-reaping exit.
    2. **Anchored group escalation** (while `AnchoredActive` — including when
       the leader exited early before an in-group descendant!):
       - If the leader is still alive, send `SIGTERM` to `-pgid` and wait
         non-reapingly up to 40% of `--shutdown-timeout-ms` (leaving the
         reserved 20% window untouched).
       - Before releasing the anchor, send `SIGKILL` to `-pgid` (guaranteed
         owned while `AnchoredActive`; ensures any surviving in-group
         descendant is killed even when the leader already exited early; note
         that an unreaped zombie leader itself keeps `kill(-pgid, 0)` visible
         until step 3).
    3. **Reap boundary & confirmation (reserved 20% window, no post-reap or
       post-retirement signals):**
       - Immediately revoke `signal_authority` once final `SIGKILL` has been
         issued and enter bounded `waitpid` (`WNOHANG` polling within the
         reserved final 20% window plus any unused remainder of
         `--shutdown-timeout-ms`).
       - If `leader_pid` is reaped -> transition handle to `Reaped` and
         perform a single immediate diagnostic `kill(-pgid, 0)` check at the
         reap boundary:
         - `ESRCH`: teardown **confirmed** (no in-group processes remain).
         - `0`, `EPERM`, or any other `errno`: teardown **unconfirmed** ->
           enter terminal `TeardownUnconfirmed`.
       - If `waitpid` times out or returns `ECHILD` / lost-proof error ->
         transition handle to `RetiredReapOnly` (signal authority permanently
         revoked) and enter terminal `TeardownUnconfirmed` with zero further
         signals or probes.
- **Terminal `TeardownUnconfirmed` (no delayed numeric re-sweep):**
  - Distinguish clean `Stopped` (zero unconfirmed process groups, no running
    child) from terminal `TeardownUnconfirmed { pgid, source }` (where `pgid`
    is retained strictly for **diagnostics/logging**, tracked independently of
    any still-running, positively owned live child when the failure came from a
    `--build-with` run).
  - Once `TeardownUnconfirmed` is latched (from any child, failed replacement,
    crash, or build teardown):
    - The retired handle's signal authority is permanently revoked: the proxy
      MUST **NEVER** re-signal (`SIGTERM`/`SIGKILL`) or re-probe
      (`kill(-pgid, 0)`) the remembered numeric `pgid` (including during
      `Drop`), and MUST **NEVER** convert `TeardownUnconfirmed` back to
      `Stopped`.
    - The proxy MUST **NEVER** execute `--build-with`, spawn another child
      generation, or auto-respawn for the remainder of the proxy session.
    - Subsequent `restart_server` calls immediately return `isError: true`,
      `ok: false`, `teardownUnconfirmed: true`, accurate `backend.running`
      (`true` if a positively owned live child survived an unconfirmed build
      teardown; `false` otherwise), and the diagnostic PID/PGID directing the
      operator to restart the proxy.
    - Non-restart forwarded requests continue to work against a positively
      owned live child (after unconfirmed build teardown) and fail with
      `-32000` when no live child is running.
    - On proxy shutdown, cleanly tear down any positively owned live child
      handle (if running), send zero signals to any retired unconfirmed PGID,
      and exit `124`.
- **Signal-authority-guarded `Drop` backstop:** Managed child and build handles
  implement `Drop` as a best-effort unwind backstop:
  - In `AnchoredActive` (`signal_authority == true`): send `SIGKILL` to `-pgid`
    once, immediately revoke `signal_authority = false`, and attempt
    non-blocking `waitpid(leader_pid, WNOHANG)`.
  - In `RetiredReapOnly` (`signal_authority == false`, e.g., after a reap
    timeout): **MUST NOT send any signal**; may at most attempt one
    non-blocking `waitpid(leader_pid, WNOHANG)` reap-only check.
  - In `Reaped`: no-op (zero signals, zero probes).
- Avoid Linux `PR_SET_PDEATHSIG` from multi-threaded `tokio` worker threads
  (where worker thread exit can spuriously signal live children).
- **Bounded readiness & restart phases (`--startup-timeout-ms`, default
  `15_000` ms):** Every post-spawn readiness phase (`initialize` replay or
  `server/discover` re-probe, and full internal `tools/list` enumeration) runs
  under `--startup-timeout-ms` and is cancellable on proxy shutdown so a live
  but silent replacement child can never hold the restart lock indefinitely.
- **Promotion gate (version + capability compatibility) & terminal failure
  after old child is stopped:**
  - MCP has no mid-session capability renegotiation (`notifications/*/list_changed`
    refreshes item lists only, never renegotiates protocol version or top-level
    capabilities). Therefore, on initial session establishment the proxy caches
    both the established version contract and the effective
    `advertised_capabilities` previously sent to the upstream client.
  - Before promoting a replacement child generation, the proxy MUST verify:
    1. **Stateful sessions:** cached `initialize` replay succeeds, the
       replacement's `protocolVersion` equals the previously negotiated
       `protocolVersion`, and its effective capabilities (after proxy
       `tools.listChanged: true` augmentation) retain every top-level
       capability key and enabled boolean sub-flag (`true`) previously
       advertised to the upstream client, followed by replaying
       `notifications/initialized`.
    2. **Stateless sessions:** cached `server/discover` re-probe returns a
       valid SEP-2575 `result`, its `supportedVersions` is a superset of the
       **full initial advertised `supportedVersions` set** returned to the
       client on initial discovery (regardless of any preferred version carried
       in the probe request's `_meta`, since MCP 2026-07-28 treats probe
       metadata as a preference while the client selects from
       `supportedVersions` post-discovery), and its effective capabilities
       retain every top-level capability key and enabled boolean sub-flag
       previously advertised to the upstream client.
    3. Full internal `tools/list` inventory completes cleanly without
       `tool_name` collision (see Decision 9).
  - If spawn, version/capability compatibility verification, or tool inventory
    fails after the old child has already been stopped, the proxy tears down
    the failed replacement's process group, transitions to `Stopped` only if
    teardown is confirmed (otherwise `TeardownUnconfirmed`), releases the
    restart lock, and returns `isError: true` with `ok: false`,
    `backend: { restarted: false, running: false }`, and the failure phase and
    incompatibility/reason.
- **Unexpected mid-session child crash:**
  - Drain buffered complete lines from child `stdout` (bounded by
    `--shutdown-timeout-ms`), deliver them to upstream `stdout`, sweep any
    remaining in-group descendants via `-pgid`, and then synthesize JSON-RPC
    `-32000` errors for all remaining unanswered entries in `pending_client`.
  - Transition to `Stopped` if teardown is confirmed, or terminal
    `TeardownUnconfirmed` if any in-group process remains unconfirmed (with no
    further builds, spawns, or stale numeric PGID signals). Keep the proxy
    alive so `tools/list` serves the restart tool and `restart_server` remains
    callable (recovering from `Stopped`, or returning terminal
    `teardownUnconfirmed: true` from `TeardownUnconfirmed`). Other forwarded
    requests fail immediately with `-32000`.
- Concurrent `restart_server` calls are rejected immediately (`isError: true`)
  while a restart is already in progress.

### 9. Restart Name Reservation, Lifetime/Invalidation, Paginated `tools/list`, and Notifications

**Decision:**
- **Reserve `tool_name` before intercepting any `tools/call`:**
  - The proxy tracks `ToolReservation`: `Unverified`, `Reserved { child_tools }`,
    or `Collision { tool_name }`.
  - On initial readiness (immediately after `initialize` +
    `notifications/initialized` in stateful mode, after `server/discover` in
    stateless mode, or lazily before processing the first `tools/list` or
    `tools/call` if a stateless client skips `server/discover`) and during
    every `restart_server` promotion, the proxy runs a complete internal
    paginated `tools/list` enumeration (following `nextCursor` up to
    `MAX_TOOL_PAGES = 64` and `MAX_TOOLS = 4096`, rejecting duplicate/looping
    cursors) under `--startup-timeout-ms`.
  - If the child does not support tools (`-32601 Method not found` or no
    `tools` capability), `child_tools` is empty and `tool_name` is `Reserved`.
  - If **any** page contains a tool whose `name == tool_name`, state becomes
    `Collision`: the proxy refuses to intercept `tools/call` for `tool_name`
    and returns JSON-RPC `-32603` on `tools/list` or `tools/call(tool_name)`
    naming the colliding tool and advising `--tool-name <other>` (and during
    `restart_server`, rejects promotion and tears down the colliding
    replacement).
  - If enumeration exceeds the page/tool cap, detects a cursor cycle, times
    out, or errors unexpectedly, state stays `Unverified`: the proxy refuses to
    claim or intercept `tool_name` (`-32603` / `isError: true`) rather than
    risking silent shadowing of an uninspected page.
- **Reservation lifetime, monotonic invalidation epoch, and in-flight scans:**
  - The proxy maintains a monotonic `tool_inventory_epoch: u64` that increments
    on every child generation change and on every incoming child
    `notifications/tools/list_changed` (even when `ToolReservation` is already
    `Unverified`).
  - Within a single running child generation, `Reserved` remains valid until
    either (a) the child emits `notifications/tools/list_changed` — which
    increments `tool_inventory_epoch` and immediately invalidates
    `ToolReservation` to `Unverified` — or (b) any observed client `tools/list`
    response page contains a tool named `tool_name`, which immediately
    transitions to `Collision` and returns `-32603`.
  - Every internal paginated `tools/list` scan snapshots `scan_epoch =
    tool_inventory_epoch` at start. Before committing the scan result to
    authorize promotion, `Reserved`, page-1 injection, or
    `tools/call(tool_name)` interception, the proxy verifies
    `tool_inventory_epoch == scan_epoch`. If a `notifications/tools/list_changed`
    (e.g., between page reads) or generation change incremented the epoch while
    the scan was in flight, the proxy MUST discard the stale scan result (never
    publishing `Reserved` from it) and retry a fresh page-1 scan within the
    **same** original `--startup-timeout-ms` deadline (bounded retry cap); if
    the deadline or retry cap is exhausted, state stays `Unverified` and the
    proxy refuses promotion/injection/interception (`-32603` / `isError: true`).
  - Whenever `ToolReservation` is `Unverified` and the client sends
    `tools/call(tool_name)` or page-1 `tools/list`, the proxy MUST run this
    epoch-checked paginated revalidation under `--startup-timeout-ms` before
    intercepting or injecting, updating the cached baseline only on an
    un-invalidated clean scan, or refusing with `-32603`.
  - **Backend contract assumption:** Backends that add tools dynamically within
    a generation are expected to honor MCP by emitting
    `notifications/tools/list_changed`; non-compliant backends that silently
    add a colliding tool without notifying are still caught and invalidated on
    the next observed `tools/list` page.
- **Single injection across paginated `tools/list`:**
  - When `ToolReservation` is `Reserved`, the proxy appends the restart tool
    descriptor **only** to responses for `tools/list` requests whose
    `params.cursor` is absent or `null` (page 1), never on subsequent
    cursor-bearing pages, guaranteeing exactly one injection per listing.
  - `inputSchema` includes `arguments` only when runtime arguments are enabled
    and `environment` only when runtime environment assignment is enabled.
- **Tool diff scope and `list_changed` notifications:**
  - `toolsAdded`, `toolsRemoved`, and `toolCount` are computed over the full
    enumerated child tool-name set (excluding the injected restart tool) before
    and after restart. When restarting from `Stopped` with no prior verified
    inventory, `baselineAvailable: false` is reported with `toolsRemoved: []`
    and `toolsAdded` equal to the newly enumerated child tools.
  - Echo resolved `arguments`, build status, and tool diff in the JSON text
    response, and emit `notifications/tools/list_changed` (plus
    `notifications/resources/list_changed` and `notifications/prompts/list_changed`
    when the child advertised those capabilities) according to
    `--notify-list-changed auto|always|never`.

### 10. Module Layout and Public Testing Seams

```text
src/
  lib.rs          -- Public re-exports and crate entrypoint helpers
  cli.rs          -- Clap CLI definitions and Config validation
  error.rs        -- Typed error hierarchy (thiserror)
  protocol.rs     -- JSON-RPC 2.0 frame types, ID allocation, augmentation
  build.rs        -- Pre-restart build runner with bounded output tail
  process.rs      -- Child spawning, process-group teardown, stderr forwarding
  proxy.rs        -- Async ProxySession state machine over AsyncRead/AsyncWrite
  bin/
    mcp-revolver.rs -- Thin CLI binary wiring stdio, tracing, and signals
tests/
  unit/           -- Public-contract unit tests (config, regex, protocol, build)
  integration/    -- End-to-end stdio proxy tests with fake MCP child fixtures
```

Exposing `ProxySession` over generic `AsyncBufRead` / `AsyncWrite` streams
enables fast, hermetic in-process integration tests in `tests/integration/`
alongside full binary-level subprocess tests.

## Risks / Trade-offs

- **[Risk] A descendant explicitly detaches from the child process group (`setsid()`/`setpgid()`)**
  → Mitigation: Documented as outside userspace process-group ownership (outer container/cgroup confinement covers detached processes; Landlock alone does not track or reclaim detached descendants); all in-group descendants are signalled via `kill(-pgid, ...)` strictly while the unreaped group leader pins the PGID against reuse.
- **[Risk] A child server sends non-JSON noise on stdout or oversized lines (> 16 MiB)**
  → Mitigation: Enforce an explicit `16 MiB` frame size cap, `256`-frame channel bounds, and `1024` max in-flight requests; tear down corrupt children to `Stopped` (or terminal `TeardownUnconfirmed`) with `-32000` error synthesis rather than panicking or OOMing.
- **[Risk] Client runtime `PATH` or `--arguments-regex`/`--envvar-regex` mistaken for a full execution sandbox**
  → Mitigation: Resolve and pin the primary executable to an absolute path from operator-owned startup inputs so runtime child `PATH` cannot retarget it; enforce mutually exclusive policy flags, injective token pre-checks on supported Unix platforms (failing closed on unsupported non-Unix targets), and document explicitly the remaining trust in the resolved executable, loader, filesystem, and `--build-with` output exposure.
- **[Risk] A replacement child hangs silently during handshake replay or `tools/list` enumeration**
  → Mitigation: Bound build (`--build-timeout-ms`) and startup/readiness (`--startup-timeout-ms`) phases and cancel them on shutdown, tearing down wedged replacements to `Stopped` and releasing the restart slot.
- **[Risk] Child exits on startup before client connects (e.g., broken code under development)**
  → Mitigation: Spawn child lazily on first client message OR allow proxy startup even when initial child launch fails, keeping the proxy alive so `tools/list` exposes `restart_server` and the agent can rebuild and recover without restarting its harness.
- **[Risk] Windows process-group teardown differs from POSIX `killpg`**
  → Mitigation: CI matrix targets Linux and macOS (`x86_64`/`arm64`) for 0.1; guard Unix `process_group` / `SIGTERM` / `SIGKILL` under `#[cfg(unix)]` with a clean `Child::kill` fallback for non-Unix compilation safety.
