## Why

MCP server development workflows need a long-lived stdio proxy that can rebuild
and restart a wrapped MCP server on demand without disconnecting the host AI
client. The previous fleet proxy (`reloaderoo` 1.1.5, TypeScript) broke
deterministically against newer MCP SDKs because it hardcoded capability schemas
and per-method SDK handlers, and it has no support for the MCP 2026-07-28
SEP-2575 `server/discover` probe used by Antigravity CLI. `mcp-revolver`
replaces it with a minimal, dependency-lean Rust raw JSON-RPC 2.0 stdio relay
that stays protocol-version agnostic and bridges both SEP-2575 and
`initialize`-first clients cleanly.

## What Changes

- Introduce a raw JSON-RPC 2.0 newline-delimited stdio relay in Rust with no
  MCP SDK dependency so non-intercepted methods, notifications, `_meta`
  fields, progress tokens, and future protocol extensions pass through
  verbatim.
- Add adaptive SEP-2575 `server/discover` and legacy `initialize` bridging
  (`--discover-mode auto|passthrough|reject`), including crash-safe `-32601`
  fallback when a legacy child exits on `server/discover` and full replay of
  the upstream client's `initialize` + `notifications/initialized` handshake on
  child restart.
- Expose an injected `restart_server` MCP tool (configurable via `--tool-name`
  and reserved only after verified full child tool enumeration, including
  paginated `tools/list`, with in-generation invalidation/revalidation on
  `notifications/tools/list_changed` or observed collision and explicit refusal
  on collision or unverified inventory) supporting:
  - Startup-pinned primary executable resolution from operator-owned inputs
    (startup `--cwd` and startup `PATH`), preventing runtime child `PATH`
    overrides from retargeting the launched executable, paired with an early
    startup format check (native binary magic or explicit `#!` shebang) and a
    verified no-fallback Unix launch primitive (`posix_spawn` without `p` or
    `execve(2)`) so unrecognized executable text files fail with `ENOEXEC`
    instead of invoking `/bin/sh`.
  - Optional pre-restart build command (`--build-with`, bounded by timeout)
    that captures build output without polluting proxy stdout and leaves the
    running child untouched when a build fails.
  - Stateless runtime `arguments` override (safe-by-default: enabled only when
    `--arguments-regex` or `--allow-arguments` is configured, mutually
    exclusive, on supported Unix platforms; omitting `arguments` reverts to
    startup defaults from `-- <command> [args...]`).
  - Boundary-preserving, full-match regex validation (`--arguments-regex`,
    rejecting empty tokens, ASCII control bytes, and ASCII whitespace inside
    tokens before space-joining so authorization matches the exact executed
    `argv` shape) applied to runtime `arguments` overrides (symmetric with
    `--envvar-regex`, leaving operator startup defaults unconstrained).
  - Child environment management modeled on Cistella's acceptance/assignment
    distinction: inherits ambient environment by default, with opt-in clean
    base (`--clear-environment` and repeatable `--inherit-envvar <NAME>`),
    startup baseline assignments (`--assign-envvar <NAME>=<VALUE>`), and
    safe-by-default stateless runtime `environment` overrides/deletions
    (`"NAME": "value"` / `"NAME": null`) enabled by mutually exclusive
    `--envvar-regex <PATTERN>` or `--allow-envvar-assignment` on supported
    Unix platforms.
  - Readiness and compatibility checks (negotiated stateful `protocolVersion`,
    full initial advertised stateless `supportedVersions` superset, plus
    non-regression of previously advertised capabilities in both modes) before
    promoting a restarted generation, explicit `Stopped` vs terminal
    `TeardownUnconfirmed` failure states if replacement or teardown fails,
    structured JSON restart reporting (`toolsAdded`, `toolsRemoved`,
    `toolCount`, `baselineAvailable`, resolved `arguments`, build status), and
    configurable `list_changed` notification emission (`--notify-list-changed`).
- Add crash-resilient child lifecycle management with identity-anchored Unix
  process-group teardown: exclusive non-reaping leader anchoring across every
  `SIGTERM`/`SIGKILL` signal for owned children, in-group descendants, and
  `--build-with` process groups (entering terminal `TeardownUnconfirmed` with
  no stale numeric PGID re-signalling or further builds/spawns if teardown
  confirmation fails), bounded restart/build/startup phases, immediate JSON-RPC
  error responses for in-flight requests orphaned by restart or unexpected
  child crash (after draining buffered child replies), and proxy survival on
  child exit so recovery happens explicitly via `restart_server`.
- Provide a proxy-only CLI surface (`mcp-revolver [options] -- <command>
  [args...]`, with `proxy` accepted as an explicit subcommand alias), relative
  or absolute `--cwd`, and stderr/file diagnostic logging (`--log-level`,
  `--log-file`).

### Non-goals (Deferred Post-0.1)

- One-shot `inspect` CLI subcommands (`reloaderoo inspect` style).
- Automatic crash-recovery restart loops (`--auto-restart`, tracked in
  `mcp-revolver:todos/proxy/1`).
- Dedicated shell-lexed `--arguments-prefix` option (tracked in
  `mcp-revolver:todos/cli/1`).
- Runtime working-directory overrides (`--allow-cd` and `--cd-constraint`,
  tracked in `mcp-revolver:todos/cli/2`).

## Capabilities

### New Capabilities
- `cli-interface`: Proxy CLI argument parsing, configuration validation
  (including startup regex validation and relative `--cwd` resolution), and
  diagnostic logging setup.
- `stdio-relay`: Raw JSON-RPC 2.0 stdio transport, bidirectional message
  forwarding, SEP-2575 `server/discover` and legacy `initialize` handshake
  bridging, capability augmentation, disjoint internal request IDs, and bounded
  backpressure.
- `server-lifecycle`: Child process supervision, `restart_server` tool
  injection, pre-restart `--build-with` execution, stateless validated runtime
  `arguments`, in-flight request failure synthesis, bounded process-group
  shutdown, post-restart tool diffing, and crash-resilient recovery.

### Modified Capabilities
<!-- None: initial crate capabilities. -->

## Impact

- **Crate & Modules**: Implements `src/lib.rs` (public library modules for CLI
  config, JSON-RPC framing/routing, handshake state, and child process
  lifecycle) and thin binary entrypoint `src/bin/mcp-revolver.rs`.
- **Dependencies**: Lean Rust dependency set (`tokio`, `serde`, `serde_json`,
  `clap`, `regex`, `tracing`, `tracing-subscriber`, `thiserror`, plus
  Unix process-group signal support via `libc` or `nix` on Unix targets). No
  MCP SDK dependency.
- **Testing**: Hermetic unit and integration test suites under `tests/unit/`
  and `tests/integration/` exercising public crate contracts and realistic
  fake stdio MCP server fixtures (stateful, SEP-2575 stateless, and
  `rmcp`-1.x-style crash-on-discover).
- **Fleet Integration**: Replaces `reloaderoo` 1.1.5 for MCP development
  workflows across Antigravity, Opencode, Muse Code, and Claude Code seats.
