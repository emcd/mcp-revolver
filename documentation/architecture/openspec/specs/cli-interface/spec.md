# cli-interface Specification

## Purpose

Defines the `mcp-revolver` CLI invocation syntax, configuration flags and defaults, startup primary-executable pinning and no-shell launch contract, startup validation of runtime override policies, and stdout/diagnostics separation.

## Requirements

### Requirement: Proxy CLI Invocation and Subcommand Alias
The CLI SHALL accept a wrapped child command after `--` using either the direct
form `mcp-revolver [options] -- <command> [args...]` or the explicit subcommand
alias `mcp-revolver proxy [options] -- <command> [args...]`. All arguments
following `<command>` SHALL serve as the child server's default startup
arguments.

#### Scenario: Direct proxy invocation with default arguments
- **WHEN** the user invokes `mcp-revolver -- cargo run -- --log-level info`
- **THEN** the proxy configures `command` as `cargo` and default arguments as
  `["run", "--", "--log-level", "info"]`

#### Scenario: Explicit proxy subcommand alias
- **WHEN** the user invokes `mcp-revolver proxy --tool-name reload -- my-server --flag`
- **THEN** the proxy parses identical options and configures `command` as
  `my-server` with default arguments `["--flag"]` and tool name `reload`

#### Scenario: Missing child command after separator
- **WHEN** the user invokes `mcp-revolver` without a child command after `--`
- **THEN** the CLI exits with a non-zero exit code and writes a clear usage
  error to `stderr` without writing to `stdout`

### Requirement: Configuration Options and Defaults
The CLI SHALL support the following options with deterministic defaults:
- `--tool-name <NAME>` (default: `restart_server`)
- `--build-with <COMMAND>` (optional pre-restart shell command)
- `--cwd <DIR>` (optional working directory, relative to current directory or
  absolute)
- `--arguments-regex <PATTERN>` (optional full-match regex enabling and
  validating runtime `arguments`)
- `--allow-arguments` (optional flag enabling unconstrained runtime `arguments`)
- `--inherit-envvar <NAME>` (repeatable; switches child to clean env and
  accepts named ambient variable)
- `--clear-environment` (optional flag starting child with an empty base env)
- `--assign-envvar <NAME>=<VALUE>` (repeatable; default environment assignment
  for the child)
- `--allow-envvar-assignment` (optional flag enabling unconstrained runtime
  `environment` overrides/deletions)
- `--envvar-regex <PATTERN>` (optional full-match regex enabling and validating
  runtime `environment` variable names)
- `--discover-mode <auto|passthrough|reject>` (default: `auto`)
- `--notify-list-changed <auto|always|never>` (default: `auto`)
- `--log-level <error|warn|info|debug|trace>` (default: `warn`)
- `--log-file <PATH>` (optional log output file)
- `--shutdown-timeout-ms <MS>` (default: `5000`, minimum: `100`)
- `--startup-timeout-ms <MS>` (default: `15000`)
- `--build-timeout-ms <MS>` (default: `120000`)

#### Scenario: Default configuration values
- **WHEN** the user invokes `mcp-revolver -- my-server` with no optional flags
- **THEN** `tool_name` is `restart_server`, `discover_mode` is `auto`,
  `notify_list_changed` is `auto`, `log_level` is `warn`, child environment
  inherits ambient variables, runtime `arguments` and `environment` are
  disabled, `shutdown_timeout_ms` is `5000`, `startup_timeout_ms` is `15000`,
  and `build_timeout_ms` is `120000`

#### Scenario: Relative working directory resolution
- **WHEN** the user passes `--cwd ./subproject` and `./subproject` is an
  existing directory relative to the proxy's current working directory
- **THEN** the resolved working directory is the canonical/joined path to
  `./subproject` and is applied to both `--build-with` and the child process

#### Scenario: Non-existent working directory fails fast
- **WHEN** the user passes `--cwd ./does-not-exist`
- **THEN** the CLI exits non-zero at startup with a diagnostic message on
  `stderr` before spawning any child process

### Requirement: Startup Primary Executable Resolution, No-Shell Launch Contract, and Platform Scope
The CLI SHALL resolve `<command>` at startup into a pinned absolute
executable path using **only** operator-owned startup inputs (resolved startup
`--cwd` for relative paths containing a path separator, or operator-owned
startup search `PATH` — from startup ambient env or startup
`--assign-envvar PATH=...` — for bare names), verifying the target exists, is
executable, and on Unix (Linux and macOS) begins with either a platform native
executable magic header (`\x7fELF` on Linux; Mach-O/universal binary magic on
macOS) or an explicit `#!` shebang as an early fail-fast check — exiting
non-zero at startup otherwise. At launch time on both Linux and macOS, every
initial spawn and `restart_server` spawn MUST execute that pinned absolute path
via a verified non-searching, no-interpreter-fallback POSIX launch primitive
(`posix_spawn` without `p` or `execve(2)` — never `execvp`/`posix_spawnp` and
never relying on `std::process::Command::env_clear()` as proof of no-fallback),
so runtime client `PATH` overrides can never retarget the primary executable
and headerless executable text files fail directly with `ENOEXEC` without ever
invoking `/bin/sh`. On unsupported non-Unix compilation targets (0.1 guarantees
Linux and macOS), the CLI MUST fail closed at startup if any runtime override
option (`--allow-arguments`, `--arguments-regex`, `--allow-envvar-assignment`,
or `--envvar-regex`) is provided. Contradictory policy pairs
(`--allow-arguments` with `--arguments-regex`, or `--allow-envvar-assignment`
with `--envvar-regex`) MUST be rejected at startup.

#### Scenario: Bare command resolved and pinned from operator startup PATH
- **WHEN** the proxy starts with bare command `demo-server` resolved from
  operator startup `PATH` directory `dir_a` and `--allow-envvar-assignment`
- **THEN** the proxy pins the absolute path `dir_a/demo-server` at startup and
  later `restart_server` calls with `environment: { "PATH": "dir_b" }` (where
  `dir_b/demo-server` also exists) still execute `dir_a/demo-server`

#### Scenario: Executable text file without shebang rejected at startup and at launch time
- **WHEN** `<command>` resolves at startup to a harmless `chmod +x` plain-text
  script lacking a `#!` shebang, OR a valid pinned executable is replaced with
  a `chmod +x` headerless plain-text file before `restart_server` launches it
- **THEN** startup validation rejects the initial file, and at launch time the
  no-fallback launch primitive (`posix_spawn`/`execve`) rejects the replaced
  headerless file directly with `ENOEXEC` with zero `/bin/sh` execution

#### Scenario: Unresolvable or non-executable command fails fast at startup
- **WHEN** the user invokes `mcp-revolver -- nonexistent-binary-xyz`
- **THEN** the CLI exits non-zero at startup with a clear error on `stderr`

#### Scenario: Contradictory broad-allow and regex flags rejected at startup
- **WHEN** the user passes both `--allow-arguments` and `--arguments-regex '^--debug$'`
  (or both `--allow-envvar-assignment` and `--envvar-regex '^AGENTMUX_.*$'`)
- **THEN** the CLI exits non-zero at startup rejecting the contradictory flags

### Requirement: Startup Validation of Arguments Regex
The CLI SHALL compile `--arguments-regex <PATTERN>` at startup as a full-match
regex (`\A(?:<PATTERN>)\z`) with `multi_line(false)` and
`dot_matches_new_line(false)`, exiting non-zero on invalid regex syntax.
Symmetric with `--envvar-regex`, `--arguments-regex` SHALL constrain runtime
`restart_server` `arguments` overrides only (leaving operator-owned startup
default arguments after `-- <command>` unconstrained, while still rejecting
NUL bytes unconditionally on all arguments).

#### Scenario: Invalid regex syntax rejected at startup
- **WHEN** the user passes `--arguments-regex '[unclosed'`
- **THEN** the CLI exits non-zero at startup with a regex compilation error on
  `stderr`

#### Scenario: Operator startup default arguments are not constrained by runtime `--arguments-regex`
- **WHEN** the user starts the proxy with
  `--arguments-regex '^--log-level (debug|info)$' -- my-server --config '/path with spaces/cfg.toml'`
- **THEN** startup succeeds because `--arguments-regex` validates runtime
  `restart_server` `arguments` overrides only, without forcing operator
  baseline flags into the client's allowlist regex

### Requirement: Startup Validation of Environment Options
The CLI SHALL validate `--inherit-envvar`, `--assign-envvar`, and
`--envvar-regex` at startup:
- Every `--inherit-envvar <NAME>` and `--assign-envvar <NAME>=<VALUE>` name
  MUST conform to POSIX env-name grammar (`[A-Za-z_][A-Za-z0-9_]*`), and
  assigned values MUST NOT contain NUL or ASCII control characters (except tab).
- Duplicate `--inherit-envvar` names and collisions between `--inherit-envvar`
  and `--assign-envvar` MUST be rejected at startup with a clear diagnostic on
  `stderr`.
- When `--envvar-regex <PATTERN>` is specified, the CLI SHALL compile it as a
  full-match regex (`\A(?:<PATTERN>)\z`) with `multi_line(false)` and
  `dot_matches_new_line(false)` and exit non-zero on invalid regex syntax.

#### Scenario: Duplicate acceptance or collision with assignment rejected
- **WHEN** the user passes `--inherit-envvar AGENTMUX_BUNDLE --assign-envvar AGENTMUX_BUNDLE=dev -- my-server`
- **THEN** the CLI exits non-zero at startup reporting the collision on `stderr`

#### Scenario: Invalid envvar regex syntax rejected at startup
- **WHEN** the user passes `--envvar-regex '[unclosed' -- my-server`
- **THEN** the CLI exits non-zero at startup with a regex compilation error on
  `stderr`

### Requirement: Pure Stdout and Configurable Diagnostics
The proxy MUST NEVER write diagnostic logs, CLI errors, or build output to
`stdout`. All proxy logs SHALL be directed to `stderr` (and optionally to
`--log-file` when provided).

#### Scenario: Diagnostics routed to stderr and optional log file
- **WHEN** the proxy runs with `--log-level debug --log-file /tmp/proxy.log`
- **THEN** diagnostic messages are written to the configured log destination
  and `stdout` contains only newline-delimited JSON-RPC 2.0 frames
