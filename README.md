# mcp-revolver

[![Tests Status](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml/badge.svg?branch=master&event=push)](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml)
[![Project License](https://img.shields.io/github/license/emcd/mcp-revolver)](https://github.com/emcd/mcp-revolver/blob/master/LICENSE.txt)
[![Package Version](https://img.shields.io/crates/v/mcp-revolver)](https://crates.io/crates/mcp-revolver/)
[![Documentation](https://docs.rs/mcp-revolver/badge.svg)](https://docs.rs/mcp-revolver/)

🎡 **Restartable stdio proxy for Model Context Protocol (MCP) servers.**

`mcp-revolver` sits between an MCP client and a stdio MCP server during
development, injecting a `restart_server` tool so you (or your agent) can
rebuild and cycle the backend without dropping the upstream client session.
Written in Rust as a raw newline-delimited JSON-RPC 2.0 relay with zero MCP
SDK coupling, it stays protocol-version agnostic and bridges both SEP-2575
`server/discover` and legacy `initialize`-first clients out of the box.

## Key Features ⭐

- **Raw JSON-RPC 2.0 relay (no MCP SDK lock-in):** Non-intercepted methods,
  notifications, server-initiated requests, `_meta` fields, and future protocol
  extensions pass through verbatim.
- **Adaptive SEP-2575 & legacy bridging:** Supports `server/discover`
  (`--discover-mode auto|passthrough|reject`), transparently recovers from
  legacy `rmcp` 1.x crash-on-discover backends, and replays cached `initialize`
  + `notifications/initialized` handshakes across restarts.
- **Optional pre-restart builds (`--build-with`):** Rebuilds before stopping
  the live child; build failures or timeouts leave the running server untouched
  and return a bounded 8 KiB output tail.
- **Flexible runtime overrides:** Optionally pass stateless `arguments`,
  `environment`, or `directory` overrides per `restart_server` call
  (unconstrained or guarded by regular expressions / canonical `--cd-constraint`
  roots), reverting automatically to startup defaults when omitted.

## Installation 📦

### Install Executable

Install from [crates.io](https://crates.io/crates/mcp-revolver):

```sh
cargo install mcp-revolver
```

### Add Library Crate

```sh
cargo add mcp-revolver
```

## Quick Examples 💡

Direct invocation or explicit `proxy` subcommand alias:

```sh
mcp-revolver [OPTIONS] -- <COMMAND> [ARGS...]
mcp-revolver proxy [OPTIONS] -- <COMMAND> [ARGS...]
```

Wrap a Rust MCP server with a pre-restart build:

```sh
mcp-revolver \
  --build-with 'cargo build' \
  -- ./target/debug/my-mcp-server --log-level info
```

Configure in an MCP client (e.g., `.mcp.json`):

```json
{
  "mcpServers": {
    "my-server": {
      "command": "mcp-revolver",
      "args": [
        "--build-with", "cargo build",
        "--",
        "./target/debug/my-mcp-server", "--log-level", "info"
      ]
    }
  }
}
```

Allow regex-constrained runtime `arguments`, `environment`, and canonical
`--cd-constraint`-bounded `directory` overrides on `restart_server` (for
example, switching across sibling git worktrees):

```sh
mcp-revolver \
  -C /work/repo-main \
  --cd-constraint /work \
  --build-with 'cargo build' \
  --arguments-regex '--log-level (debug|info|warn)' \
  --inherit-envvar PATH \
  --assign-envvar RUST_LOG=info \
  --envvar-regex '^APP_.*$' \
  -- ./target/debug/my-mcp-server --log-level info
```

For full client configurations, `-C`/`--cd`/`--cwd` and `--cd-constraint`
usage, `restart_server` JSON request/response examples, SEP-2575 bridging
behavior, exit codes, and library embedding details, see
[documentation/usage.md](documentation/usage.md).

## CLI Options

| Option | Default | Purpose |
| --- | --- | --- |
| `--tool-name <NAME>` | `restart_server` | Name of the injected restart tool (collision-checked across full paginated `tools/list`). |
| `--build-with <COMMAND>` | none | Shell command run in the effective working directory (ambient env) before stopping the live child. |
| `-C, --cd <DIR>` | current dir | Startup working directory (relative or absolute) for `--build-with` and the child process (`--cwd` accepted as a visible alias). |
| `--allow-cd` | `false` | Enables unconstrained runtime `directory` overrides on the restart tool. Mutually exclusive with `--cd-constraint`. |
| `--cd-constraint <PATH>` | none (repeatable) | Enables runtime `directory` overrides restricted to paths canonicalizing at or below at least one constraint root (disjunction; relative roots resolve against `-C`/`--cd`). Mutually exclusive with `--allow-cd`. |
| `--arguments-regex <PATTERN>` | none | Enables/validates runtime `arguments` via full-match regex with token boundary pre-check. Mutually exclusive with `--allow-arguments`. |
| `--allow-arguments` | `false` | Enables unconstrained runtime `arguments` overrides. Mutually exclusive with `--arguments-regex`. |
| `--clear-environment` | `false` | Starts the child from an empty base environment instead of inheriting ambient env. |
| `--inherit-envvar <NAME>` | none (repeatable) | Starts the child from an empty base env and inherits only named ambient variables. |
| `--assign-envvar <NAME=VALUE>` | none (repeatable) | Baseline environment assignment applied to the child on startup and every restart. |
| `--envvar-regex <PATTERN>` | none | Enables/validates runtime `environment` override/deletion keys via full-match regex. Mutually exclusive with `--allow-envvar-assignment`. |
| `--allow-envvar-assignment` | `false` | Enables unconstrained runtime `environment` overrides and `null` deletions. Mutually exclusive with `--envvar-regex`. |
| `--discover-mode <MODE>` | `auto` | SEP-2575 `server/discover` policy: `auto`, `passthrough`, or `reject`. |
| `--notify-list-changed <MODE>` | `auto` | Post-restart `notifications/*/list_changed` policy: `auto`, `always`, or `never`. |
| `--log-level <LEVEL>` | `warn` | Diagnostic verbosity (`error`, `warn`, `info`, `debug`, `trace`) written strictly to `stderr`. |
| `--log-file <PATH>` | none | Optional log file receiving diagnostics alongside `stderr`. |
| `--shutdown-timeout-ms <MS>` | `5000` | Bounded teardown budget (`>= 100` ms; 40/40/20 on Unix; up to 80% graceful `stdin`-close / 20% reserved Job confirmation on Windows). |
| `--startup-timeout-ms <MS>` | `15000` | Bounded readiness handshake and paginated `tools/list` timeout (`>= 100` ms). |
| `--build-timeout-ms <MS>` | `120000` | Bounded `--build-with` execution timeout (`>= 100` ms). |

## Inspirations & Comparison

`mcp-revolver` was directly inspired by
[cameroncooke/reloaderoo](https://github.com/cameroncooke/reloaderoo), which
pioneered the `restart_server` MCP proxy workflow and whose `proxy` subcommand
syntax `mcp-revolver` accepts as an alias for easy migration. We also surveyed
[0xHayd3n/mcp-reloader](https://github.com/0xHayd3n/mcp-reloader) and
[yotsuda/mcp-sitter](https://github.com/yotsuda/mcp-sitter) while deciding
whether to adopt an existing proxy or build a raw JSON-RPC relay in Rust.

| Aspect | `mcp-revolver` | [`reloaderoo`](https://github.com/cameroncooke/reloaderoo) | [`mcp-reloader`](https://github.com/0xHayd3n/mcp-reloader) | [`mcp-sitter`](https://github.com/yotsuda/mcp-sitter) |
| --- | --- | --- | --- | --- |
| **Runtime** | Compiled Rust binary | TypeScript / Node.js | TypeScript / Node.js | .NET NativeAOT (via npm) |
| **Protocol handling** | Raw JSON-RPC 2.0 (no MCP SDK) | TypeScript MCP SDK | Minimal JS/TS relay | Native stdio supervisor |
| **SEP-2575 `server/discover`** | Adaptive (`auto` / `passthrough` / `reject`) + legacy fallback | No (1.1.5) | No | No |
| **Pre-restart builds** | Built-in `--build-with` (preserves live child on failure) | External | External | External |
| **Runtime overrides** | Stateless `arguments`, `environment` & `directory` (guarded or allow) | Static launch | Static launch | Static launch |
| **Process teardown** | Identity-anchored Unix process-group & Windows Job Object teardown | Child kill | Child kill | Supervised kill (`sitter_kill`) |
| **Extra modes** | Proxy-only | Proxy + `inspect` CLI | Proxy / watcher | Control tools (`sitter_status`, `sitter_child_stderr`) |
| **Maintenance / fit** | Actively maintained; Linux, macOS & Windows (x86_64 & arm64) | Dormant since 1.1.5; breaks on newer MCP SDKs | Minimal 0.1.0 prototype | Active, but no `linux-arm64` binaries |

If you want a one-shot CLI inspector (`reloaderoo inspect`) for legacy stdio
servers, `reloaderoo` remains a handy reference. For day-to-day agentic MCP
development across modern and legacy clients, `mcp-revolver` is designed as a
drop-in proxy replacement.

## Documentation 📚

- [Usage & Operations Guide](documentation/usage.md) — MCP client configs,
  build/override recipes, SEP-2575 bridging, exit codes, and embedding contract
- [Changelog](CHANGELOG.md) — release history
- OpenSpec capability specifications:
  [cli-interface](documentation/architecture/openspec/specs/cli-interface/spec.md),
  [stdio-relay](documentation/architecture/openspec/specs/stdio-relay/spec.md),
  [server-lifecycle](documentation/architecture/openspec/specs/server-lifecycle/spec.md)

## Contribution 🤝

Contribution to this project is welcome! However, it must follow the [code of
conduct](https://emcd.github.io/documentation-common/v1/sphinx-html/common/conduct.html)
for the project.

Please file bug reports and feature requests in the [issue
tracker](https://github.com/emcd/mcp-revolver/issues) or submit
[pull requests](https://github.com/emcd/mcp-revolver/pulls) to
improve the source code or documentation.

For development guidance and standards, please see the [development
guide](https://emcd.github.io/documentation-common/v1/sphinx-html/common/contribution.html).

## Additional Indicia

[![Last Commit](https://img.shields.io/github/last-commit/emcd/mcp-revolver)](https://github.com/emcd/mcp-revolver/)
[![Copier](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/copier-org/copier/master/img/badge/badge-grayscale-inverted-border-orange.json)](https://github.com/copier-org/copier)
[![pre-commit](https://img.shields.io/badge/pre--commit-enabled-brightgreen?logo=pre-commit)](https://github.com/pre-commit/pre-commit)
[![Rust](https://img.shields.io/badge/language-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![Downloads](https://img.shields.io/crates/d/mcp-revolver)](https://crates.io/crates/mcp-revolver/)

## Other Projects by This Author 🌟

- [agentmux](https://github.com/emcd/agentmux) ([agentmux](https://crates.io/crates/agentmux/) on Crates.io) — 📡 Provides **relays for inter-agent communication** and a single pane of glass for managing multiple agent harness sessions.
- [cistella](https://github.com/emcd/cistella) ([cistella](https://crates.io/crates/cistella/) on Crates.io) — 🧱 A **sandboxing application** which **isolates agent sessions** via various technologies.
- [nb-mcp-server](https://github.com/emcd/nb-mcp-server) ([nb-mcp-server](https://crates.io/crates/nb-mcp-server/) on Crates.io) — 🗒️ An MCP server wrapping the `nb` CLI for **LLM-friendly note-taking**.
- [python-accretive](https://github.com/emcd/python-accretive) ([accretive](https://pypi.org/project/accretive/) on PyPI) — 🌌 A Python library package providing **accretive data structures**.
- [python-classcore](https://github.com/emcd/python-classcore) ([classcore](https://pypi.org/project/classcore/) on PyPI) — 🏭 Foundational Python class factories and decorators for immutability and concealment.
- [python-detextive](https://github.com/emcd/python-detextive) ([detextive](https://pypi.org/project/detextive/) on PyPI) — 🕵️ Consolidated text detection (MIME types, character sets, line separators) for Python.
- [python-dynadoc](https://github.com/emcd/python-dynadoc) ([dynadoc](https://pypi.org/project/dynadoc/) on PyPI) — 📝 Bridges rich annotations and automatic documentation generation in Python.
- [python-falsifier](https://github.com/emcd/python-falsifier) ([falsifier](https://pypi.org/project/falsifier/) on PyPI) — 🎭 Base class for falsey objects in Python.
- [python-frigid](https://github.com/emcd/python-frigid) ([frigid](https://pypi.org/project/frigid/) on PyPI) — 🔒 Immutable data structures for Python.
- [python-ictr](https://github.com/emcd/python-ictr) ([ictr](https://pypi.org/project/ictr/) on PyPI) — 🍦 Non-intrusive debugging with flavored traces and configurable outputs.

## License

This project is licensed under the terms of the Apache-2.0 license.
