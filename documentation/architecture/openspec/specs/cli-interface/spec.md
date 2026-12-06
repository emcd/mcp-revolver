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
- `-C` / `--cd <DIR>` (visible alias `--cwd <DIR>`; optional startup working
  directory, relative to current directory or absolute)
- `--allow-cd` (optional flag enabling unconstrained runtime `directory`
  overrides on the restart tool; mutually exclusive with `--cd-constraint`)
- `--cd-constraint <PATH>` (repeatable; enables runtime `directory` overrides
  restricted to existing directories at or below at least one constraint root;
  mutually exclusive with `--allow-cd`)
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
  inherits ambient variables, runtime `arguments`, `environment`, and
  `directory` are disabled, `shutdown_timeout_ms` is `5000`,
  `startup_timeout_ms` is `15000`, and `build_timeout_ms` is `120000`

#### Scenario: Relative working directory resolution with `-C`, `--cd`, and `--cwd`
- **WHEN** the user passes `-C ./subproject`, `--cd ./subproject`, or
  `--cwd ./subproject` and `./subproject` is an existing directory relative to
  the proxy's current working directory
- **THEN** all three spellings parse identically, resolve to the canonicalized
  path of `./subproject`, and apply to both `--build-with` and the child
  process

#### Scenario: Non-existent working directory fails fast
- **WHEN** the user passes `--cd ./does-not-exist` (or `-C` / `--cwd`)
- **THEN** the CLI exits non-zero at startup with a diagnostic message on
  `stderr` before spawning any child process

### Requirement: Startup Primary Executable Resolution, No-Shell Launch Contract, and Platform Scope
The CLI SHALL resolve `<command>` at startup into a validated absolute
executable path using **only** operator-owned startup inputs (resolved startup
`-C`/`--cd`/`--cwd` for relative paths containing a path separator or Windows
drive prefix, or operator-owned startup search `PATH` — from startup ambient
env or startup `--assign-envvar PATH=...`, matched using UTF-16 ordinal
case-insensitive equivalence on Windows — for bare names), verifying the target
exists, is executable, and conforms to the platform native executable format as
an early fail-fast diagnostic check — exiting non-zero at startup otherwise:
- Absolute `<command>` paths and bare `PATH`-resolved `<command>` names SHALL
  remain permanently pinned to the startup-resolved absolute path for the
  entire session (including when `restart_server` supplies a runtime
  `directory`).
- Explicit relative `<command>` paths containing a path separator (for example
  `./target/debug/my-server`) SHALL be validated against the startup working
  directory at startup. On `restart_server`, when `directory` is omitted or
  `null`, the proxy SHALL retain the startup-selected path; when an explicit
  runtime `directory` override is supplied, the proxy SHALL re-resolve
  `<command>` against that validated effective `directory`. In **both** cases,
  the proxy SHALL preflight-validate the selected path under the same platform
  executable and PE/magic checks after any `--build-with` completes and before
  stopping the live child (preserving the live child on failure). Because
  `<command>` is operator-owned rather than client-supplied, an
  operator-configured parent-traversing relative `<command>` (such as
  `../shared/bin/my-server`) is permitted even if it resolves outside the
  selected `directory` or `--cd-constraint` root, subject to the same
  executable validation.
- On Unix (Linux and macOS), the target MUST begin with either a platform
  native executable magic header (`\x7fELF` on Linux; Mach-O/universal binary
  magic on macOS) or an explicit `#!` shebang. At launch time on both Linux
  and macOS, every initial spawn and `restart_server` spawn MUST execute the
  resolved absolute path via a verified non-searching, no-interpreter-fallback
  POSIX launch primitive (`posix_spawn` without `p` or `execve(2)` — never
  `execvp`/`posix_spawnp` and never relying on
  `std::process::Command::env_clear()` as proof of no-fallback), so runtime
  client `PATH` overrides can never retarget the primary executable and
  headerless executable text files fail directly with `ENOEXEC` without ever
  invoking `/bin/sh`.
- On Windows, bare-name lookup SHALL probe only the exact name (if it ends in
  `.exe` ASCII case-insensitively) or `<command>.exe` — never arbitrary
  `PATHEXT` script or shortcut extensions such as `.bat`, `.cmd`, `.pif`,
  `.ps1`, `.vbs`, or `.js`. Startup validation and pre-launch preflight SHALL
  verify that the resolved target has a `.exe` extension and a valid Windows PE
  header (`MZ` DOS magic plus `PE\0\0` at `e_lfanew`) as a fail-fast diagnostic
  check (not a TOCTOU-free byte-identity proof; wrapped executables are assumed
  to reside in operator-trusted directories). At launch time on Windows, every
  initial spawn and `restart_server` spawn MUST invoke `CreateProcessW`
  directly with explicit `lpApplicationName` set to the resolved `.exe`
  absolute path (so Windows's `NtCreateUserProcess` loads a native PE image
  directly and returns `ERROR_BAD_EXE_FORMAT` on non-PE contents without ever
  falling back to `cmd.exe`) and `lpCommandLine` serialized under standard
  Microsoft C/C++ runtime (MSVC / `CommandLineToArgvW`) quoting rules (the
  supported `argv` parser contract on Windows).
- On unsupported compilation targets outside Linux, macOS, and Windows, the CLI
  MUST fail closed at startup if any runtime override option
  (`--allow-arguments`, `--arguments-regex`, `--allow-envvar-assignment`,
  `--envvar-regex`, `--allow-cd`, or `--cd-constraint`) is provided.
  Contradictory policy pairs (`--allow-arguments` with `--arguments-regex`,
  `--allow-envvar-assignment` with `--envvar-regex`, or `--allow-cd` with
  `--cd-constraint`) MUST be rejected at startup on all platforms.

#### Scenario: Bare command resolved and pinned from operator startup PATH
- **WHEN** the proxy starts with bare command `demo-server` resolved from
  operator startup `PATH` directory `dir_a` and `--allow-envvar-assignment`
- **THEN** the proxy pins the absolute path `dir_a/demo-server` (or
  `dir_a\demo-server.exe` on Windows) at startup and later `restart_server`
  calls with `environment: { "PATH": "dir_b" }` (where `dir_b/demo-server` or
  `dir_b\demo-server.exe` also exists) still execute the pinned `dir_a` binary

#### Scenario: Executable text file without shebang rejected at startup and at launch time on Unix
- **WHEN** on Unix `<command>` resolves at startup to a harmless `chmod +x`
  plain-text script lacking a `#!` shebang, OR a valid resolved executable is
  replaced with a `chmod +x` headerless plain-text file before `restart_server`
  launches it
- **THEN** startup validation rejects the initial file, and at launch time the
  no-fallback launch primitive (`posix_spawn`/`execve`) rejects the replaced
  headerless file directly with `ENOEXEC` with zero `/bin/sh` execution

#### Scenario: Batch, PIF, or non-PE file rejected at startup and launch time on Windows
- **WHEN** on Windows `<command>` resolves at startup to a `.bat`, `.cmd`, or
  `.pif` file or a non-PE file renamed to `.exe`, OR a valid resolved `.exe` is
  replaced with non-PE contents before `restart_server` launches it
- **THEN** startup validation rejects the initial file, and launch-time
  verification and `CreateProcessW` reject the replaced non-PE file with zero
  `cmd.exe` execution

#### Scenario: Unresolvable or non-executable command fails fast at startup
- **WHEN** the user invokes `mcp-revolver -- nonexistent-binary-xyz`
- **THEN** the CLI exits non-zero at startup with a clear error on `stderr`

#### Scenario: Contradictory broad-allow and constraint flags rejected at startup
- **WHEN** the user passes both `--allow-arguments` and `--arguments-regex '^--debug$'`,
  both `--allow-envvar-assignment` and `--envvar-regex '^AGENTMUX_.*$'`, or
  both `--allow-cd` and `--cd-constraint /tmp`
- **THEN** the CLI exits non-zero at startup rejecting the contradictory flags

### Requirement: Startup Validation of Working Directory Constraint Options
The CLI SHALL validate `--allow-cd` and repeatable `--cd-constraint <PATH>` at
startup:
- `--allow-cd` and `--cd-constraint` MUST be mutually exclusive on all
  platforms; supplying both SHALL exit non-zero at startup.
- Each `--cd-constraint <PATH>` MUST be non-empty, contain no NUL (`0x00`)
  bytes, and (on Windows) MUST NOT be an ambiguous drive-relative or drive-less
  root-relative path (such as `C:foo` or `\foo`).
- Relative `--cd-constraint <PATH>` values (for example `--cd-constraint .` or
  `--cd-constraint ..`) SHALL resolve against the resolved startup working
  directory (`-C`/`--cd`/`--cwd`, or process current directory when omitted),
  not an arbitrary ambient caller directory.
- Every `--cd-constraint <PATH>` MUST exist, be a directory, and canonicalize
  via `std::fs::canonicalize` at startup; any missing path, non-directory, or
  canonicalization error SHALL exit non-zero at startup with a clear diagnostic
  on `stderr` before spawning any child process.
- Symmetric with `--arguments-regex` and `--envvar-regex`, `--cd-constraint`
  SHALL be a runtime-only boundary and MUST NOT require the operator-owned
  startup `-C`/`--cd`/`--cwd` directory to lie within `--cd-constraint`.
- On Windows, when `--build-with` is configured, the resolved startup
  `-C`/`--cd`/`--cwd` directory MUST translate safely and exactly to a
  `cmd.exe`-compatible standard local drive path (rejecting UNC paths,
  extended-length verbatim-only paths `>= 248` UTF-16 code units, components
  ending in space/dot, reserved DOS device names, or paths failing canonical
  round-trip equality); otherwise startup SHALL fail closed non-zero on
  `stderr` before spawning any child process. When `--build-with` is not
  configured, native PE child launches are not subject to `cmd.exe`'s shell
  `cwd` restriction.

#### Scenario: Unsupported Windows startup directory fails fast when `--build-with` is configured
- **WHEN** on Windows the user invokes `mcp-revolver --build-with 'echo ok' -C <unsupported-cmd-cwd> -- my-server.exe`
  where `<unsupported-cmd-cwd>` is a UNC path or an overlong verbatim-only
  directory that cannot safely translate to an exact `cmd.exe` drive path
- **THEN** startup fails closed with a non-zero exit code and diagnostic on
  `stderr` without launching `cmd.exe` or the child process

#### Scenario: Relative `--cd-constraint .` resolves against startup `-C` directory
- **WHEN** the proxy starts with `-C /work/repo --cd-constraint . -- my-server`
  while the invoking shell's current directory is `/tmp`
- **THEN** startup succeeds and the canonicalized constraint root is the
  canonical path of `/work/repo` (not `/tmp`)

#### Scenario: Startup `-C` outside `--cd-constraint` is permitted
- **WHEN** the proxy starts with `-C /work/main --cd-constraint /work/sandboxes -- my-server`
  where both directories exist
- **THEN** startup succeeds because `--cd-constraint` governs runtime
  `restart_server` `directory` overrides only, without rejecting the operator's
  startup working directory

#### Scenario: Non-existent or file `--cd-constraint` fails fast at startup
- **WHEN** the user passes `--cd-constraint ./does-not-exist` or passes a path
  to a regular file
- **THEN** the CLI exits non-zero at startup with a diagnostic message on
  `stderr` before spawning any child process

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
  MUST conform to ASCII POSIX env-name grammar (`[A-Za-z_][A-Za-z0-9_]*`), and
  assigned values MUST NOT contain NUL or ASCII control characters (except tab).
- Duplicate `--inherit-envvar` names, duplicate `--assign-envvar` names, and
  collisions between `--inherit-envvar` and `--assign-envvar` MUST be rejected
  at startup with a clear diagnostic on `stderr` (comparing variable names
  case-sensitively on Unix and using UTF-16 ordinal case-insensitive
  equivalence on Windows).
- When `--envvar-regex <PATTERN>` is specified, the CLI SHALL compile it as a
  full-match regex (`\A(?:<PATTERN>)\z`) with `multi_line(false)` and
  `dot_matches_new_line(false)` and exit non-zero on invalid regex syntax. On
  Windows, `--envvar-regex` is explicitly a spelling-based check on the
  caller-submitted JSON key rather than a case-sensitive OS namespace; because
  effective Windows environment variables are case-insensitive, restrictions
  intended to protect an OS variable MUST cover all equivalent spellings (e.g.,
  using explicit name-prefix allowlists rather than relying on letter case to
  exclude variables such as `PATH` or `ComSpec`).

#### Scenario: Duplicate acceptance or collision with assignment rejected
- **WHEN** the user passes `--inherit-envvar AGENTMUX_BUNDLE --assign-envvar AGENTMUX_BUNDLE=dev -- my-server`
- **THEN** the CLI exits non-zero at startup reporting the collision on `stderr`

#### Scenario: Case-insensitive environment collision or duplicate assignment rejected on Windows
- **WHEN** on Windows the user passes `--inherit-envvar Path --assign-envvar PATH=C:\bin -- my-server.exe`
  or `--assign-envvar Foo=1 --assign-envvar FOO=2 -- my-server.exe`
- **THEN** the CLI exits non-zero at startup reporting the case-insensitive
  collision or duplicate assignment on `stderr`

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
