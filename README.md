# mcp-revolver

[![Tests Status](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml/badge.svg?branch=master&event=push)](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml)
[![Project License](https://img.shields.io/badge/license-Apache--2.0-blue)](https://spdx.org/licenses/Apache-2.0.html)
[![Package Version](https://img.shields.io/crates/v/mcp-revolver)](https://crates.io/crates/mcp-revolver/)
[![Documentation](https://docs.rs/mcp-revolver/badge.svg)](https://docs.rs/mcp-revolver/)

Restartable stdio proxy for Model Context Protocol (MCP) servers.

`mcp-revolver` sits between an MCP client and a stdio MCP server during
development workflows, providing a `restart_server` tool without dropping the
upstream client connection. It speaks raw newline-delimited JSON-RPC 2.0 (no
MCP SDK coupling), with day-one adaptive support for SEP-2575
`server/discover` alongside legacy `initialize`-first clients.

## Installation

Add the library crate to your project:

```sh
cargo add mcp-revolver
```

Install the executable:

```sh
cargo install mcp-revolver
```

## Usage

Direct form or explicit `proxy` subcommand alias:

```sh
mcp-revolver [OPTIONS] -- <COMMAND> [ARGS...]
mcp-revolver proxy [OPTIONS] -- <COMMAND> [ARGS...]
```

### Quick Start Examples

Wrap a Rust MCP server with a pre-restart build:

```sh
mcp-revolver \
  --cwd ./my-mcp-server \
  --build-with 'cargo build' \
  -- ./target/debug/my-mcp-server --log-level info
```

Allow constrained runtime `arguments` and `environment` overrides on
`restart_server`:

```sh
mcp-revolver \
  --arguments-regex '--log-level (debug|info|warn)' \
  --inherit-envvar PATH \
  --assign-envvar RUST_LOG=info \
  --envvar-regex '^APP_.*$' \
  -- ./target/debug/my-mcp-server --log-level info
```

### CLI Options

| Option | Default | Purpose |
| --- | --- | --- |
| `--tool-name <NAME>` | `restart_server` | Name of the injected MCP restart tool (reserved only after verifying the full paginated child `tools/list`). |
| `--build-with <COMMAND>` | none | Optional shell command executed in `--cwd` using the proxy's ambient environment before tearing down the live child. |
| `--cwd <DIR>` | current dir | Working directory (relative or absolute) for both `--build-with` and the wrapped child process. |
| `--arguments-regex <PATTERN>` | none | Enables and constrains runtime `arguments` overrides via full-match regex (`\A(?:...)\z`) with an injective per-token whitespace/control-byte pre-check. Mutually exclusive with `--allow-arguments`. |
| `--allow-arguments` | `false` | Enables unconstrained runtime `arguments` overrides on `restart_server`. Mutually exclusive with `--arguments-regex`. |
| `--clear-environment` | `false` | Starts the child process from an empty base environment instead of inheriting ambient variables. |
| `--inherit-envvar <NAME>` | none (repeatable) | Starts the child from an empty base environment and inherits only explicitly named ambient variables. |
| `--assign-envvar <NAME=VALUE>` | none (repeatable) | Baseline environment variable assignment overlaid onto the child environment on startup and every restart. |
| `--envvar-regex <PATTERN>` | none | Enables and constrains runtime `environment` override/deletion keys via full-match regex (`\A(?:...)\z`). Mutually exclusive with `--allow-envvar-assignment`. |
| `--allow-envvar-assignment` | `false` | Enables unconstrained runtime `environment` overrides and `null` deletions. Mutually exclusive with `--envvar-regex`. |
| `--discover-mode <MODE>` | `auto` | SEP-2575 `server/discover` policy: `auto` (forward; transparently respawn and reply `-32601` if a legacy child exits on probe), `passthrough`, or `reject`. |
| `--notify-list-changed <MODE>` | `auto` | Post-restart `notifications/*/list_changed` policy: `auto`, `always`, or `never`. |
| `--log-level <LEVEL>` | `warn` | Diagnostic log verbosity (`error`, `warn`, `info`, `debug`, `trace`) written strictly to `stderr` (never `stdout`). |
| `--log-file <PATH>` | none | Optional file path receiving proxy diagnostic logs in addition to `stderr`. |
| `--shutdown-timeout-ms <MS>` | `5000` | Bounded teardown budget (`>= 100` ms), partitioned 40% graceful `stdin` close / 40% `SIGTERM` / 20% reserved post-`SIGKILL` reap window. |
| `--startup-timeout-ms <MS>` | `15000` | Bounded readiness handshake and paginated `tools/list` timeout (`>= 100` ms). |
| `--build-timeout-ms <MS>` | `120000` | Bounded `--build-with` execution timeout (`>= 100` ms). |

### SEP-2575 `server/discover` and Legacy `initialize` Bridging

- **Stateless (`server/discover`)**: In `auto` or `passthrough` mode, a valid
  `server/discover` result is returned with `capabilities.tools.listChanged =
  true`. On restart, `mcp-revolver` re-probes `server/discover` and verifies
  that the replacement retains the full initial `supportedVersions` set and all
  previously advertised capabilities before promoting it.
- **Legacy `rmcp` 1.x crash-on-discover**: In `auto` mode, if a legacy child
  exits immediately upon receiving `server/discover`, `mcp-revolver` tears down
  the crashed child cleanly, transparently respawns a fresh child with startup
  defaults, and returns JSON-RPC `-32601` (`Method not found`) so the client
  falls back cleanly to `initialize`.
- **Stateful (`initialize`)**: `initialize` params, negotiated
  `protocolVersion`, effective capabilities, and `notifications/initialized`
  are cached and replayed on restart. Replacements negotiating a different
  `protocolVersion` or dropping advertised capabilities are rejected without
  silent translation.

### Calling `restart_server`

Invoke the injected tool via `tools/call`:

```json
{
  "jsonrpc": "2.0",
  "id": 42,
  "method": "tools/call",
  "params": {
    "name": "restart_server",
    "arguments": {
      "reason": "rebuild after editing handler",
      "arguments": ["--log-level", "debug"],
      "environment": {
        "APP_TRACE": "1",
        "APP_OLD_FLAG": null
      }
    }
  }
}
```

Both `arguments` and `environment` are **stateless**: omitting them on a later
`restart_server` call reverts to the original startup defaults. The tool
returns a structured JSON summary inside `result.content[0].text` reporting
`ok`, `arguments`, `build` (including an 8 KiB bounded `outputTail`),
`backend`, `baselineAvailable`, `toolsAdded`, `toolsRemoved`, and `toolCount`.

### Operational and Security Guarantees

- **Primary executable pinning and no-shell `execve`**: `<command>` is resolved
  once at startup from operator-owned `--cwd` and startup `PATH` and launched
  directly on Linux and macOS via `fork` + `setpgid(0, 0)` + `execve(2)` (never
  `execvp`/`posix_spawnp`). Runtime child `PATH` overrides cannot retarget the
  primary executable, and headerless executable plain-text files fail directly
  with `ENOEXEC` without `/bin/sh` fallback.
- **Runtime-only policy regexes**: `--arguments-regex` and `--envvar-regex`
  govern runtime `restart_server` overrides only; operator-supplied startup
  default arguments and `--assign-envvar` entries remain unconstrained.
- **Identity-anchored process-group teardown**: Every child and `--build-with`
  command runs in its own Unix process group (`pgid == leader_pid`) held
  unreaped via `WNOWAIT` until after group signalling, preventing stale-PID
  signalling. If teardown cannot be confirmed, `mcp-revolver` latches terminal
  `TeardownUnconfirmed`, refuses further builds or spawns, never re-signals the
  retired PGID, and exits with code `124` on shutdown.
- **Trust boundary**: `--build-with` executes an operator-configured shell
  command (not a sandbox), and any client on the MCP connection may trigger it
  and read its bounded 8 KiB output tail. Descendants that explicitly detach
  via `setsid()`/`setpgid()` require outer container or cgroup confinement.
- **Resource bounds**: `16 MiB` maximum JSON-RPC frame size, `256`-frame
  bounded channels, `1024` maximum concurrent in-flight client requests, and
  `64`-page / `4096`-tool inventory caps.

## Additional Badges

[![Last Commit](https://img.shields.io/github/last-commit/emcd/mcp-revolver)](https://github.com/emcd/mcp-revolver/)
[![Copier](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/copier-org/copier/master/img/badge/badge-grayscale-inverted-border-orange.json)](https://github.com/copier-org/copier)
[![pre-commit](https://img.shields.io/badge/pre--commit-enabled-brightgreen?logo=pre-commit)](https://github.com/pre-commit/pre-commit)
[![Downloads](https://img.shields.io/crates/d/mcp-revolver)](https://crates.io/crates/mcp-revolver/)

## Contribution

Contribution to this project is welcome! However, it must follow the [code of
conduct](https://emcd.github.io/documentation-common/v1/sphinx-html/common/conduct.html)
for the project.

Please file bug reports and feature requests in the [issue
tracker](https://github.com/emcd/mcp-revolver/issues) or submit
[pull requests](https://github.com/emcd/mcp-revolver/pulls) to
improve the source code or documentation.

For development guidance and standards, please see the [development
guide](https://emcd.github.io/documentation-common/v1/sphinx-html/common/contribution.html).

## License

This project is licensed under the terms of the Apache-2.0 license.
