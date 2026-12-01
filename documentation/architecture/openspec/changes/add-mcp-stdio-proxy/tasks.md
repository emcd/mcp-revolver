## 1. Crate Setup and Dependencies

- [x] 1.1 Add runtime and dev dependencies to `Cargo.toml` (`tokio`, `serde`,
  `serde_json`, `clap`, `regex`, `tracing`, `tracing-subscriber`, `thiserror`,
  and Unix process-group signal support) and update `Cargo.lock`.
- [x] 1.2 Define public module structure in `src/lib.rs` (`cli`, `error`,
  `protocol`, `build`, `process`, `proxy`) and typed error hierarchy in
  `src/error.rs`.

## 2. CLI Configuration and Validation

- [x] 2.1 Implement `src/cli.rs` with `mcp-revolver [options] -- <command>
  [args...]` and `proxy` subcommand alias, including `--tool-name`,
  `--build-with`, `--cwd`, `--arguments-regex`, `--allow-arguments`,
  `--inherit-envvar`, `--clear-environment`, `--assign-envvar`,
  `--allow-envvar-assignment`, `--envvar-regex`, `--discover-mode`,
  `--notify-list-changed`, `--log-level`, `--log-file`,
  `--shutdown-timeout-ms`, `--startup-timeout-ms`, and `--build-timeout-ms`.
- [x] 2.2 Implement relative/absolute `--cwd` resolution, startup resolution
  and absolute-path pinning of `<command>` from operator-owned inputs (startup
  `--cwd` and startup `PATH`) with Unix native-magic/`#!` shebang verification
  (rejecting headerless executable text files to prevent `execvp` `ENOEXEC`
  shell fallback), mutual-exclusion rejection of contradictory broad-allow +
  regex pairs (`--allow-arguments`/`--arguments-regex`,
  `--allow-envvar-assignment`/`--envvar-regex`), fail-closed refusal of runtime
  override flags on non-Unix targets, categorical boundary-preserving argument
  pre-check (rejecting empty tokens, ASCII control bytes, and internal ASCII
  whitespace under `--arguments-regex`, and NUL unconditionally), full-match
  `--arguments-regex` and `--envvar-regex` compilation at startup
  (`\A(?:...)\z`, `multi_line(false)`, `dot_matches_new_line(false)`,
  symmetrically scoping both regexes to runtime overrides only), POSIX env-name
  grammar checks, and duplicate/collision checks between `--inherit-envvar` and
  `--assign-envvar`.
- [x] 2.3 Add public-contract unit tests in `tests/unit/` covering CLI parsing,
  `proxy` alias, defaults, `--cwd` validation, primary executable pinning from
  startup `PATH`/`--cwd`, headerless executable text-file rejection (no
  `/bin/sh` fallback), contradictory flag rejection, distinct `argv` shape /
  embedded-space / control-byte rejection, regex full-match checks, and
  environment acceptance/assignment validation.

## 3. JSON-RPC 2.0 Framing and Protocol Augmentation

- [x] 3.1 Implement `src/protocol.rs` for newline-delimited JSON-RPC 2.0 frame
  parsing/serialization, disjoint internal request ID generation, client
  request classification (`server/discover`, `initialize`,
  `notifications/initialized`, `tools/list`, `tools/call`, passthrough, and
  client responses to server-initiated requests).
- [x] 3.2 Implement `capabilities.tools.listChanged = true` augmentation
  (preserving child `serverInfo` and other capabilities), `restart_server` tool
  descriptor injection with collision detection, structured JSON-RPC error
  builders (`-32601`, `-32603`, `-32000`), and `list_changed` notification
  builders.
- [x] 3.3 Add public-contract unit tests in `tests/unit/` covering framing,
  capability augmentation, tool collision guard, internal ID disjointness, and
  tool schema generation (with and without runtime arguments enabled).

## 4. Build Runner and Child Process Lifecycle

- [x] 4.1 Implement `src/build.rs` to execute `--build-with` in the resolved
  working directory in its own process group under `--build-timeout-ms`, with
  null stdin, a bounded `8 KiB` stdout/stderr tail buffer isolated from proxy
  stdout, cancellation support, identity-anchored process-group teardown
  (non-reaping observation while signalling `-pgid`, single reap + `ESRCH`
  confirmation at reap boundary, zero post-reap signals), and an
  identity-guarded `Drop` backstop.
- [x] 4.2 Implement `src/process.rs` to spawn child processes using the
  startup-pinned absolute executable path via a verified non-searching,
  no-interpreter-fallback Unix launch primitive (`posix_spawn` without `p`
  with `POSIX_SPAWN_SETPGROUP`, or `fork` + `setpgid(0, 0)` + `execve(2)` —
  never `execvp`/`posix_spawnp` and never relying on `Command::env_clear()` as
  proof of no-fallback), explicit materialized child environment (ambient
  default vs `--clear-environment`/`--inherit-envvar` + `--assign-envvar` +
  stateless runtime overlay/deletion), Unix process-group isolation
  (`pgid == leader_pid`), explicit handle ownership states (`AnchoredActive`,
  `RetiredReapOnly`, `Reaped`) separating signal authority from reap state,
  exclusive non-reaping leader exit observation (`waitid(..., WEXITED |
  WNOWAIT)`), child stderr forwarding to proxy stderr, single-budget
  identity-anchored teardown (`--shutdown-timeout-ms >= 100` partitioned 40%
  graceful `stdin` close / 40% `SIGTERM` / 20% reserved post-`SIGKILL` reap
  window: `SIGTERM`/`SIGKILL` to `-pgid` strictly in `AnchoredActive`,
  permanently revoking signal authority on final kill, reap timeout, `ECHILD`,
  or reap, with immediate `ESRCH` vs `0`/`EPERM` check at reap boundary and
  zero post-revocation signals), and a signal-authority-guarded `Drop`
  backstop (reap-only in `RetiredReapOnly`, no-op in `Reaped`).
- [x] 4.3 Add public-contract unit tests in `tests/unit/` covering build
  success/failure/timeout/output-tail truncation, launch-time `ENOEXEC`
  rejection of a harmless `chmod +x` headerless plain-text file directly
  through the production process launcher (proving zero `/bin/sh` fallback on
  Linux and macOS without relying on the startup header check), deterministic
  simulated recycled-number refusal (`Reaped`/`ECHILD`), deterministic terminal
  reap timeout followed by `Drop` (asserting zero signals from `Drop`, zero
  probes promoting to `Stopped`, and optional reap-only cleanup), and real
  benign leader-exits-first in-group descendant cleanup (both child and
  `--build-with`, plus a child ignoring `SIGTERM`).

## 5. Async Proxy Coordinator and Restart State Machine

- [x] 5.1 Implement `src/proxy.rs` (`ProxySession` over generic
  `AsyncBufRead`/`AsyncWrite`) with explicit resource bounds (`16 MiB` max
  frame, `256`-frame channels, `1024` max in-flight requests), oversized/stalled
  peer handling, bidirectional passthrough (including server-initiated requests
  and client responses), buffered-reply draining before child-exit error
  synthesis, and stdout purity.
- [x] 5.2 Implement adaptive SEP-2575 `server/discover` bridging
  (`auto`/`passthrough`/`reject`, including transparent child respawn and
  `-32601` fallback when a legacy child crashes on `server/discover`), legacy
  `initialize` + `notifications/initialized` caching/replay, full paginated
  internal `tools/list` inventory (`64` pages / `4096` tools cap, cursor-cycle
  detection) to reserve `tool_name` before intercepting any `tools/call`,
  monotonic `tool_inventory_epoch` invalidation on
  `notifications/tools/list_changed` (discarding and retrying stale in-flight
  scans within the original `--startup-timeout-ms` deadline) or observed
  collision with revalidation before interception, and single injection on
  page 1 only.
- [x] 5.3 Implement serialized `restart_server` execution: terminal
  `TeardownUnconfirmed` refusal (no stale numeric PGID signals/probes and no
  further builds or spawns), boundary-preserving runtime `arguments` and
  `environment` opt-in & full-match regex validation, stateless defaults-reuse
  on omitted `arguments`/`environment` (including `"NAME": null` deletions),
  bounded `--build-with` gating (leaving live child intact on failure/timeout,
  keeping `--build-with` on proxy ambient env, and latching terminal
  `TeardownUnconfirmed` if build teardown is unconfirmed), in-flight client
  request `-32000` synthesis, identity-anchored teardown and respawn using the
  startup-pinned absolute executable, bounded readiness & version/capability
  compatibility gate under `--startup-timeout-ms` (matching stateful
  `protocolVersion`, retaining the full initial advertised stateless
  `supportedVersions` set regardless of probe preference, and non-regression
  of advertised capabilities; transitioning to `Stopped` or terminal
  `TeardownUnconfirmed` on post-teardown failure), full-inventory `tools/list`
  diff (`toolsAdded`, `toolsRemoved`, `toolCount`, `baselineAvailable`), and
  `--notify-list-changed` emission.
- [x] 5.4 Implement crash-resilient `Stopped` and terminal
  `TeardownUnconfirmed` states: drain buffered complete replies on unexpected
  child exit, perform identity-anchored group teardown while the crashed leader
  is still unreaped, synthesize `-32000` for remaining unanswered requests,
  enter `Stopped` only when teardown is confirmed (otherwise terminal
  `TeardownUnconfirmed` refusing all further builds/spawns and stale numeric
  PGID signals/probes), keep proxy alive with `tools/list` exposing the restart
  tool, and allow clean recovery via `restart_server` only from `Stopped`.

## 6. Binary Entrypoint, Integration Tests, and Documentation

- [ ] 6.1 Wire `src/bin/mcp-revolver.rs` with CLI parsing, `tracing` setup to
  `stderr` / optional `--log-file`, signal handling (`SIGINT`/`SIGTERM`/`SIGHUP`)
  with cancellation of in-flight build/restart phases, and exit code `124` on
  unconfirmed teardown or stalled drain.
- [ ] 6.2 Add end-to-end integration tests in `tests/integration/` with
  hermetic fake stdio MCP server fixtures covering: stateful `initialize`-first
  relay and restart, protocol-version mismatch and dropped-capability rejection
  on stateful and stateless restarts (including stateless `supportedVersions`
  omission despite probe preference match), SEP-2575 stateless `server/discover`
  relay and restart, legacy `rmcp`-1.x-style crash-on-discover recovery,
  paginated `tools/list` single injection + page-2 collision refusal before
  `tools/list` + in-generation `notifications/tools/list_changed` invalidation
  (both before scan and mid-scan between pages) + cursor-cycle refusal,
  `--build-with` pass/fail/timeout preservation (including unconfirmed build
  teardown keeping the positively owned live server forwarding and reporting
  `backend.running: true` while permanently refusing further builds/spawns),
  harmless two-candidate `PATH` lookup regression proving runtime child `PATH`
  cannot retarget the pinned primary executable, both startup and launch-time
  `ENOEXEC` rejection of a harmless `chmod +x` headerless plain-text file
  (including replacing a valid executable before `restart_server`, proving zero
  `/bin/sh` fallback), stateless `arguments`
  (incl. space-in-token and control-byte rejection) and `environment` overrides
  (incl. `null` deletion, `--clear-environment`/`--inherit-envvar`, regex
  rejection), unexpected child crash with buffered-reply draining + recovery,
  terminal `TeardownUnconfirmed` (both after reap timeout + `Drop` and after
  lost anchor) refusing stale numeric PGID signals/probes and blocking
  subsequent builds/spawns, hung replacement `--startup-timeout-ms` recovery,
  oversized frame & in-flight cap bounds, server-initiated requests,
  unresponsive child `SIGKILL` teardown, and benign leader-exits-first in-group
  grandchild termination across restart, build, and shutdown.
- [ ] 6.3 Update `README.md` and `CHANGELOG.md` (`[Unreleased]`) with CLI
  usage, options, SEP-2575 behavior, and `restart_server` examples; verify
  `cargo fmt --check`, `clippy`, `nextest`, doctests, `linecheck`, and
  `pre-commit` hooks pass cleanly.
