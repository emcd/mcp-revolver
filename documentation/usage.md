# Usage & Operations Guide

This guide covers end-to-end workflows, MCP client configurations, build and
override recipes, protocol bridging details, lifecycle semantics, and library
embedding requirements for `mcp-revolver`.

## MCP Client Configuration

`mcp-revolver` speaks newline-delimited JSON-RPC 2.0 on `stdin`/`stdout` and
sends all diagnostics strictly to `stderr` (and optionally `--log-file`). It
drops into any stdio MCP client configuration.

### Rust Server with Pre-Restart Build (`.mcp.json`)

```json
{
  "mcpServers": {
    "my-rust-mcp": {
      "command": "mcp-revolver",
      "args": [
        "-C", "/path/to/my-rust-mcp",
        "--build-with", "cargo build",
        "--log-level", "info",
        "--log-file", "/tmp/mcp-revolver.log",
        "--",
        "./target/debug/my-rust-mcp",
        "--config", "dev.toml"
      ]
    }
  }
}
```

### Python (`uv`) or Node Server

```json
{
  "mcpServers": {
    "my-py-mcp": {
      "command": "mcp-revolver",
      "args": [
        "--cd", "/path/to/my-py-mcp",
        "--build-with", "uv sync --frozen",
        "--",
        ".venv/bin/my-py-mcp"
      ]
    }
  }
}
```

> **Note:** Both `mcp-revolver [OPTIONS] -- <CMD> [ARGS...]` and the explicit
> `mcp-revolver proxy [OPTIONS] -- <CMD> [ARGS...]` alias are accepted, so
> existing `reloaderoo proxy -- ...` entries migrate by swapping the binary
> name. Startup working directory accepts `-C`, `--cd`, or the backwards-compatible
> visible alias `--cwd`.

## Pre-Restart Builds (`--build-with`)

When `--build-with <COMMAND>` is configured:

1. `mcp-revolver` runs `<COMMAND>` via `/bin/sh -c` on Unix or pinned system
   `cmd.exe /d /s /c` (resolved from `GetSystemDirectoryW` + `\cmd.exe`, never
   runtime `PATH`) on Windows in the **effective working directory** for that
   restart (the validated runtime `directory` override when supplied, or the
   resolved startup `-C`/`--cd`/`--cwd` otherwise), using the proxy's **native
   ambient environment** unchanged (not the child's scrubbed environment), with
   `stdin` redirected to `/dev/null` (Unix) or `NUL` (Windows).
2. On Windows, when `--build-with` is configured, both startup `-C`/`--cd`/`--cwd`
   and runtime `directory` must translate safely and exactly from canonical
   `\\?\X:\...` to a standard `cmd.exe`-compatible local drive path (`X:\...`,
   `< 248` UTF-16 code units, no UNC paths, no `.`/`..` or trailing space/dot
   segments, no reserved DOS device names, and `fs::canonicalize` round-trip
   equality). Unsupported paths fail closed before launching `cmd.exe` and
   without stopping the live child, preventing `cmd.exe` from silently falling
   back to `%SystemRoot%`.
3. Combined build `stdout` and `stderr` are captured into a bounded **8 KiB
   tail** (never written to proxy `stdout`).
4. The build runs in its own Unix process group or private Win32 Job Object
   under `--build-timeout-ms` (default `120000` ms) and is cancellable on proxy
   shutdown.
5. If the build exits non-zero or times out, the build process group is swept
   cleanly, the **existing live child remains untouched**, and `restart_server`
   returns `isError: true` with `build.exitCode`, `build.timedOut`, and
   `build.outputTail`.
6. Only after the build exits `0` with confirmed group cleanup (and any
   explicit relative `<COMMAND>` passes post-build executable preflight) does
   `mcp-revolver` tear down the old child and spawn the replacement.

> **Trust boundary:** `--build-with` runs an operator-configured shell command
> (not a sandbox), and any client on the MCP connection may invoke
> `restart_server` and read the bounded 8 KiB output tail. Keep secrets out of
> build commands and build output.

## Runtime Overrides (`arguments`, `environment` & `directory`)

Runtime `arguments`, `environment`, and `directory` on `restart_server` are
all **disabled by default** and **stateless**: omitting them (or passing
`null`) on a subsequent `restart_server` call reverts to the original startup
defaults.

### Arguments Policy

- Disabled by default: any `restart_server` call supplying `arguments` returns
  `isError: true` and leaves the live child running.
- `--arguments-regex <PATTERN>`: enables runtime `arguments: string[]` and
  validates every override against full-match `\A(?:<PATTERN>)\z`
  (`multi_line(false)`, `dot_matches_new_line(false)`).
  - Before space-joining tokens for regex matching, a categorical pre-check
    rejects empty tokens (`""`), ASCII control bytes (`0x00..=0x1F`, `0x7F`),
    and ASCII whitespace (`0x20`, `\t`, `\v`, `\f`) inside any token, so a
    single token like `"--log-level debug"` can never spoof two tokens.
  - Operator startup defaults after `-- <COMMAND>` are **not** constrained by
    `--arguments-regex` (symmetric with `--envvar-regex`); NUL bytes are
    rejected unconditionally everywhere.
- `--allow-arguments`: enables unconstrained runtime `arguments` (mutually
  exclusive with `--arguments-regex`).
- **Windows primary executables & `argv` parser contract:** On Windows,
  `<COMMAND>` must resolve to a native PE `.exe` binary (`.bat`, `.cmd`,
  `.pif`, `.ps1`, `.vbs`, and `.js` wrappers are rejected; launch scripts via
  their native interpreter `.exe`, e.g., `python.exe script.py` or
  `node.exe dist\index.js`). Arguments are serialized directly to
  `CreateProcessW` using standard Microsoft C/C++ runtime (UCRT/MSVC) /
  `CommandLineToArgvW` quoting rules (the supported `argv` parser contract on
  Windows, used by Rust, Python, Node.js, Go, .NET, and C/C++). Wrapped
  executables are assumed to reside in operator-trusted directories.

### Environment Policy (Cistella-Style Composition)

Child environment construction separates base inheritance, baseline startup
assignments, and runtime overrides:

1. **Base environment:**
   - Default (neither `--clear-environment` nor `--inherit-envvar`): inherits
     the proxy's ambient environment.
   - Opt-in clean base (`--clear-environment` and/or repeatable
     `--inherit-envvar <NAME>`): starts empty and copies only the explicitly
     named ambient variables (when set).
2. **Startup baseline assignments (`--assign-envvar NAME=VALUE`):**
   - Overlaid onto the child base on initial launch and every restart.
   - Validated at startup (POSIX env-name grammar; no NUL or non-tab ASCII
     control characters; no duplicate `--inherit-envvar`, duplicate
     `--assign-envvar`, or `--inherit-envvar`/`--assign-envvar` collisions,
     compared case-sensitively on Unix and UTF-16 ordinal case-insensitively on
     Windows).
   - Not constrained by `--envvar-regex`.
3. **Runtime overrides (`environment` object on `restart_server`):**
   - Enabled only by mutually exclusive `--envvar-regex <PATTERN>` or
     `--allow-envvar-assignment`.
   - Maps variable names to string values (set/override) or `null`
     (remove/unset for that launch only).
   - Duplicate-aware raw-frame intake refuses repeated identical JSON keys
     (including after JSON escape decoding) and ambiguous enclosing fields on
     all platforms, and refuses equivalent-case runtime keys (`set/set`,
     `set/null`, `null/null`) on Windows, leaving the live child untouched.
   - Runtime `PATH` overrides can never retarget the primary executable, which
     is resolved and pinned once at startup from operator inputs.
4. **Windows environment notes:**
   - The native ambient environment is captured directly as ordered UTF-16
     (`GetEnvironmentStringsW`), preserving Unicode variable names, unpaired
     surrogates, and `=X:` drive-cwd pseudo-variables without UTF-8 conversion.
   - When using `--clear-environment` on Windows, most native binaries (and
     WinSock/Python/Node) require `--inherit-envvar SystemRoot` (and often
     `TEMP`/`PATHEXT`).
   - **Spelling-based `--envvar-regex` policy warning:** On Windows, the OS
     environment namespace is case-insensitive (`CompareStringOrdinal`), while
     `--envvar-regex` matches the caller-submitted JSON key **spelling**
     verbatim. Do **not** rely on letter case to exclude sensitive Windows
     variables (for example, `^[a-z_]+$` would admit `"path"` and mutate
     Windows `PATH`/`Path`). Restrictions protecting an OS variable must cover
     all equivalent spellings — prefer explicit name-prefix allowlists (e.g.,
     `^APP_.*$`, or `(?i)^APP_.*$` when accepting case variants).

### Working Directory Policy (`directory`)

Runtime `directory` lets a client switch working directories on `restart_server`
(for example, moving between sibling git worktrees) without restarting the
proxy session:

- **Disabled by default:** Unless `--allow-cd` or `--cd-constraint <PATH>` is
  configured, `directory` is omitted from the `restart_server` schema and any
  call supplying a non-null `directory` fails in `validation` before
  `--build-with` or child teardown.
- **`--cd-constraint <PATH>` (repeatable, mutually exclusive with `--allow-cd`):**
  - Restricts runtime `directory` overrides to existing directories whose
    canonicalized path (`std::fs::canonicalize`) satisfies component-wise
    `Path::starts_with` against at least one canonicalized constraint root
    (disjunction), blocking `..` traversal and symlink escapes.
  - Relative `--cd-constraint` values (such as `--cd-constraint .` or
    `--cd-constraint ..`) resolve against the resolved startup `-C`/`--cd`/`--cwd`
    directory and are validated/canonicalized at startup.
  - `--cd-constraint` is a **runtime-only** boundary (symmetric with
    `--arguments-regex` and `--envvar-regex`): the startup `-C`/`--cd`/`--cwd`
    directory itself is not required to lie inside `--cd-constraint`, and
    omitting `directory` (or passing `null`) always reverts statelessly to the
    startup working directory.
- **`--allow-cd` (mutually exclusive with `--cd-constraint`):** Enables
  unconstrained runtime `directory` overrides to any existing directory.
- **Stateless relative resolution & input checks:** Relative runtime `directory`
  values always resolve against the **fixed startup working directory** (never
  chaining across restarts). Empty strings, NUL bytes, non-directory paths,
  duplicate raw-frame `directory` keys, and (on Windows) ambiguous
  drive-relative / root-relative paths (`C:foo`, `\foo`) fail closed in
  `validation` before `--build-with` or teardown.
- **Explicit relative `<COMMAND>` vs. pinned commands:**
  - Absolute `<COMMAND>` paths and bare `PATH`-resolved names (for example
    `python3` or `cargo`) stay permanently startup-pinned across directory
    switches.
  - Explicit relative `<COMMAND>` paths containing a path separator (for
    example `./target/debug/my-server` or `../shared/bin/server`) retain the
    startup-selected path when `directory` is omitted or `null`, or re-resolve
    against the validated runtime `directory` when explicitly supplied. In
    **both** cases, the selected executable is preflight-validated **after**
    any `--build-with` succeeds and **before** stopping the live child, leaving
    the live child untouched if missing or invalid. Operator-supplied
    parent-traversing relative commands (such as `../shared/bin/server`) remain
    permitted even outside the selected directory or `--cd-constraint` root,
    subject to the same executable checks.
- **Windows `cmd.exe` vs. native PE child `cwd`:** When `--build-with` is
  configured on Windows, unsupported shell directories (UNC paths, `>= 248`
  UTF-16 code units, reserved DOS device names, trailing space/dot segments)
  fail closed at startup and runtime before `cmd.exe` runs or the live child is
  stopped. When `--build-with` is not configured, native PE children use the
  safely de-verbatimized drive path when available and retain the canonical
  verbatim path otherwise.
- **Trust boundary & validation-time scope:** Enabling `--allow-cd` or
  `--cd-constraint` delegates initial execution-location selection to the MCP
  client and therefore opts into trusting code, configuration, build files, and
  relative script arguments loaded from allowed directories even when
  `<COMMAND>` remains startup-pinned. `--cd-constraint` validates only the
  initial working directory at validation time (it is not a filesystem sandbox
  or TOCTOU lock against concurrent path or symlink mutations during
  `--build-with`).

Example combining worktree switching, hermetic child env, and constrained
runtime overrides:

```sh
mcp-revolver \
  -C /work/repo-main \
  --cd-constraint /work \
  --build-with 'cargo build' \
  --clear-environment \
  --inherit-envvar PATH \
  --inherit-envvar HOME \
  --assign-envvar RUST_LOG=info \
  --envvar-regex '^APP_(MODE|TRACE|FEATURE_.*)$' \
  --arguments-regex '^--(verbose|port [0-9]{4})$' \
  -- ./target/debug/my-server --config ./dev.toml
```

### Calling `restart_server`

Request:

```json
{
  "jsonrpc": "2.0",
  "id": 42,
  "method": "tools/call",
  "params": {
    "name": "restart_server",
    "arguments": {
      "reason": "rebuild after editing handler",
      "directory": "../repo-wt2",
      "arguments": ["--verbose"],
      "environment": {
        "APP_TRACE": "1",
        "APP_MODE": null
      }
    }
  }
}
```

Successful response (`result.content[0].text` contains pretty-printed JSON):

```json
{
  "ok": true,
  "reason": "rebuild after editing handler",
  "arguments": ["--verbose"],
  "directory": "/work/repo-wt2",
  "build": {
    "ran": true,
    "exitCode": 0,
    "timedOut": false,
    "cancelled": false,
    "outputTail": ""
  },
  "backend": {
    "restarted": true,
    "running": true,
    "pid": 48120
  },
  "baselineAvailable": true,
  "toolsAdded": ["new_tool"],
  "toolsRemoved": ["deprecated_tool"],
  "toolCount": 7
}
```

## Tool Reservation & Collision Guard

Before injecting `restart_server` (or `--tool-name <NAME>`) into page 1 of
`tools/list` or intercepting `tools/call`:

- `mcp-revolver` enumerates the child's full paginated `tools/list` (up to 64
  pages / 4096 tools, rejecting repeated cursors) under `--startup-timeout-ms`.
- If the child already exposes a tool with the same name on any page,
  `mcp-revolver` refuses to shadow it and returns JSON-RPC `-32603` advising
  `--tool-name <other>`.
- Incoming `notifications/tools/list_changed` notices increment an internal
  `tool_inventory_epoch`, invalidating any cached reservation (and discarding
  any in-flight scan) so revalidation runs before the next injection or
  interception.
- Pagination injection happens **only on page 1** (`params.cursor` absent or
  `null`), never duplicating the restart tool on subsequent pages.

## SEP-2575 `server/discover` & Legacy `initialize` Bridging

- **Stateless SEP-2575 (`server/discover`):** In `auto` or `passthrough` mode,
  a successful `server/discover` reply is augmented with
  `capabilities.tools.listChanged = true`, and `mcp-revolver` caches the full
  initial `supportedVersions` set and advertised capabilities. On restart, the
  replacement is re-probed and must retain every initially advertised version
  and capability before promotion.
- **Legacy `rmcp` 1.x crash-on-discover (`--discover-mode auto`):** If a
  legacy child exits immediately upon receiving `server/discover`,
  `mcp-revolver` cleans up the exited child, transparently respawns a fresh
  child with startup defaults, and replies with JSON-RPC `-32601`
  (`Method not found`) so the client falls back cleanly to `initialize`.
- **Short-circuit (`--discover-mode reject`):** Answers `server/discover`
  immediately with `-32601` without forwarding it to the child.
- **Stateful (`initialize`):** Caches `initialize` params, negotiated
  `protocolVersion`, advertised capabilities, and `notifications/initialized`,
  replaying them on restart and rejecting replacements that negotiate a
  different `protocolVersion` or drop advertised capabilities.
- **Change notifications (`--notify-list-changed`):**
  - `auto` (default): emits `notifications/tools/list_changed` when the child
    tool set changed (or baseline was unavailable), plus resource/prompt
    change notifications when advertised by the child.
  - `always`: always emits `notifications/tools/list_changed` after a
    successful restart.
  - `never`: suppresses all post-restart `list_changed` notifications while
    still reporting `toolsAdded`/`toolsRemoved` in the tool result.

## Lifecycle, Teardown, Resource Bounds & Exit Codes

### Identity-Anchored Process-Group Teardown

Every child server and `--build-with` command runs in its own Unix process
group (`pgid == leader_pid`):

- `<COMMAND>` is pinned at startup and executed via `fork` + `setpgid(0, 0)` +
  `execve(2)` with atomic `O_CLOEXEC` internal pipes (`pipe2` on Linux/BSDs,
  lock-serialized on non-`pipe2` Unix targets) relocated outside standard
  descriptors `0..=2`.
- Teardown runs within a single `--shutdown-timeout-ms` budget (`>= 100` ms)
  partitioned as **40% graceful `stdin` close / 40% `SIGTERM` / 20% reserved
  post-`SIGKILL` reap window**.
- The leader PID is held unreaped via `waitid(WNOWAIT)` until after signalling
  `-pgid`, preventing stale-PID signalling even if the leader exits before an
  in-group grandchild.
- If teardown cannot be confirmed (`kill(-pgid, 0) != ESRCH`, `ECHILD`, or
  reap timeout), signal authority is permanently revoked and `mcp-revolver`
  latches terminal `TeardownUnconfirmed`: no further builds or spawns are
  allowed, the retired PGID is never re-signalled or re-probed, and proxy
  shutdown exits with code `124`.
- Descendants that explicitly detach via `setsid()`/`setpgid()` leave the
  process group and require outer container/cgroup confinement (for example
  [cistella](https://github.com/emcd/cistella)).

### Windows Job Object Teardown & Event-Specific Shutdown Guarantees

On Windows (Windows 10 / 11 / Server 2019+, `x86_64` and `arm64`), every child
server and `--build-with` process runs inside its own **private,
non-inheritable Win32 Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, no
breakaway flags, never exposed or placed in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`)
atomically associated at creation via `PROC_THREAD_ATTRIBUTE_JOB_LIST`
alongside stdio-only `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and peer-verified,
user-SID-DACL-protected IOCP named pipes (`D:P(A;;GA;;;<user-sid>)`):

- **Fail-closed enclosing Job refusal:** If the proxy runs inside an
  incompatible enclosing Job Object or attribute-list creation fails, launch
  fails closed with a typed spawn refusal and zero uncontained fallback.
- **Handle-only teardown (zero outbound `GenerateConsoleCtrlEvent`):** Within
  `--shutdown-timeout-ms`, Windows closes child `stdin` and waits up to 80%
  without emitting numeric console-group signals, then calls
  `TerminateJobObject` once via the private Job handle and polls read-only
  `QueryInformationJobObject` (`ActiveProcesses == 0`) within the reserved 20%
  (+ unused remainder) confirmation window, latching terminal
  `TeardownUnconfirmed` (exit `124`) if active processes remain at deadline.
- **Event-specific shutdown guarantees:** Inbound upstream `stdin` EOF,
  `Ctrl-C`, and `Ctrl-Break` execute full bounded teardown, outbound drain,
  and deterministic `0`/`124` exit codes. OS-forced `CTRL_CLOSE_EVENT` and
  `CTRL_SHUTDOWN_EVENT` trigger best-effort early shutdown backed by
  asynchronous kernel `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on close of the
  proxy's last private Job handle (no claim of synchronous exit completion,
  graceful drain, or exit-`124` reporting under OS-forced termination).
- **Authority & trust scope:** Job ownership is lifecycle management, not a
  same-user security sandbox. Kill-on-close applies strictly to Job-contained
  members when the last Job handle closes (assuming no external actor with
  privilege over the proxy duplicates that handle), and does not govern work
  delegated to external processes or Windows services outside the Job.

### Crash Survival

If the child exits unexpectedly mid-session, `mcp-revolver` drains any complete
buffered replies on child `stdout`, runs identity-anchored group teardown,
synthesizes JSON-RPC `-32000` errors for remaining in-flight requests, and
stays alive in `Stopped` (provided teardown was confirmed) so the client can
recover explicitly via `restart_server`.

### Resource Bounds

- `16 MiB` maximum JSON-RPC frame size (oversized child frames tear down the
  child and enter `Stopped`; oversized upstream client frames shut down the
  proxy with exit code `1`).
- `256`-frame bounded internal queues.
- `1024` maximum concurrent in-flight client requests (excess requests are
  rejected immediately with `-32000`).
- `64`-page / `4096`-tool inventory scan caps.
- `8 KiB` captured build output tail.

### Process Exit Codes

| Exit Code | Meaning |
| --- | --- |
| `0` | Clean termination (upstream `stdin` EOF, Unix `SIGINT`/`SIGTERM`/`SIGHUP`, or Windows inbound `Ctrl-C`/`Ctrl-Break` with confirmed teardown and drained `stdout`). |
| `1` | Runtime error (for example an oversized upstream `stdin` frame or async runtime initialization failure). |
| `2` | Startup configuration/validation failure (bad flags, missing `-- <command>`, invalid regex, invalid `-C`/`--cd`/`--cwd` or `--cd-constraint`, unsupported Windows `--build-with` working directory, or `SIGCHLD` setup failure). |
| `124` | Terminal `TeardownUnconfirmed` latched for a child or build group, or upstream `stdout` drain stalled past `--shutdown-timeout-ms`. |

## Library Embedding Host Preconditions

The standalone `mcp-revolver` binary configures `SIGCHLD` to `SIG_DFL` at
startup automatically. If you embed the `mcp_revolver` library crate directly
(`ProxySession` with `SystemProxyRuntime`, `spawn_child_process`,
`spawn_child_with_registrar`, or `run_build_command`) on Unix:

1. **Exclusive `SIGCHLD` policy:** `SIGCHLD` must remain `SIG_DFL` without
   `SA_NOCLDWAIT` for the **entire lifetime** of all managed children and build
   groups. Library preflight rejects `SIG_IGN`, `SA_NOCLDWAIT`, and custom
   `SIGCHLD` handlers before `fork()` without mutating host signal state, but
   cannot detect later mutations.
2. **No competing child waiter:** The host process must not run a competing
   reaper (such as `waitpid(-1)` or a custom `SIGCHLD` handler) that can
   collect managed leaders.
3. **Non-`pipe2` Unix targets (e.g., macOS):** Library-internal spawns
   serialize non-atomic `pipe()` + `FD_CLOEXEC` setup with `fork()`, but a
   crate-private lock cannot cover unrelated host process creation. On targets
   without `pipe2(O_CLOEXEC)`, avoid concurrent unrelated host process creation
   that can inherit file descriptors (including `fork()` and host spawn APIs)
   while library spawns are in flight.

If you embed the `mcp_revolver` library crate directly on **Windows**:

1. **Handle-inheritance window:** `mcp-revolver` keeps all child and build
   stdio handles non-inheritable through peer-PID verification and holds a
   crate-internal lock continuously from `SetHandleInformation(HANDLE_FLAG_INHERIT)`
   through `CreateProcessW` (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`) and closing
   every parent copy on both success and error paths. However, a crate-internal
   lock cannot prevent unrelated host code in the same process from racing a
   raw `CreateProcessW(..., bInheritHandles = TRUE)` call *without* an
   attribute list during that brief window; avoid such concurrent unguarded
   inheritable spawns while library spawns are in flight.
2. **Cooperative shutdown vs. abrupt future drop:** Inside `ProxySession`,
   spawns and rollbacks are driven cooperatively via `shutdown_rx` to a
   deterministic `Confirmed` or `TeardownUnconfirmed` (`exit 124`) outcome. If
   a direct library caller abruptly drops an in-flight `spawn_child_process`
   future, `ManagedGroupHandle::drop` issues state-gated `TerminateJobObject`
   and closes the private Job handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`),
   without awaiting or returning a confirmation verdict.
3. **Private Job-handle trust scope:** Job kill-on-close governs Job-contained
   members on last-handle close (lifecycle management, not a same-user security
   sandbox; assumes no external privileged actor duplicates the proxy's private
   Job handle and does not cover work delegated to external Windows services).
