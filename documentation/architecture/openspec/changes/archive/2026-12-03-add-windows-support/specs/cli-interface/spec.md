## MODIFIED Requirements

### Requirement: Startup Primary Executable Resolution, No-Shell Launch Contract, and Platform Scope
The CLI SHALL resolve `<command>` at startup into a pinned absolute
executable path using **only** operator-owned startup inputs (resolved startup
`--cwd` for relative paths containing a path separator or Windows drive prefix,
or operator-owned startup search `PATH` — from startup ambient env or startup
`--assign-envvar PATH=...`, matched using UTF-16 ordinal case-insensitive
equivalence on Windows — for bare names), verifying the target exists, is
executable, and conforms to the platform native executable format as an early
fail-fast diagnostic check — exiting non-zero at startup otherwise:
- On Unix (Linux and macOS), the target MUST begin with either a platform
  native executable magic header (`\x7fELF` on Linux; Mach-O/universal binary
  magic on macOS) or an explicit `#!` shebang. At launch time on both Linux
  and macOS, every initial spawn and `restart_server` spawn MUST execute that
  pinned absolute path via a verified non-searching, no-interpreter-fallback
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
  verify that the pinned target has a `.exe` extension and a valid Windows PE
  header (`MZ` DOS magic plus `PE\0\0` at `e_lfanew`) as a fail-fast diagnostic
  check (not a TOCTOU-free byte-identity proof; wrapped executables are assumed
  to reside in operator-trusted directories). At launch time on Windows, every
  initial spawn and `restart_server` spawn MUST invoke `CreateProcessW`
  directly with explicit `lpApplicationName` set to the pinned `.exe` absolute
  path (so Windows's `NtCreateUserProcess` loads a native PE image directly and
  returns `ERROR_BAD_EXE_FORMAT` on non-PE contents without ever falling back
  to `cmd.exe`) and `lpCommandLine` serialized under standard Microsoft C/C++
  runtime (MSVC / `CommandLineToArgvW`) quoting rules (the supported `argv`
  parser contract on Windows).
- On unsupported compilation targets outside Linux, macOS, and Windows, the CLI
  MUST fail closed at startup if any runtime override option
  (`--allow-arguments`, `--arguments-regex`, `--allow-envvar-assignment`, or
  `--envvar-regex`) is provided. Contradictory policy pairs
  (`--allow-arguments` with `--arguments-regex`, or `--allow-envvar-assignment`
  with `--envvar-regex`) MUST be rejected at startup on all platforms.

#### Scenario: Bare command resolved and pinned from operator startup PATH
- **WHEN** the proxy starts with bare command `demo-server` resolved from
  operator startup `PATH` directory `dir_a` and `--allow-envvar-assignment`
- **THEN** the proxy pins the absolute path `dir_a/demo-server` (or
  `dir_a\demo-server.exe` on Windows) at startup and later `restart_server`
  calls with `environment: { "PATH": "dir_b" }` (where `dir_b/demo-server` or
  `dir_b\demo-server.exe` also exists) still execute the pinned `dir_a` binary

#### Scenario: Executable text file without shebang rejected at startup and at launch time on Unix
- **WHEN** on Unix `<command>` resolves at startup to a harmless `chmod +x`
  plain-text script lacking a `#!` shebang, OR a valid pinned executable is
  replaced with a `chmod +x` headerless plain-text file before `restart_server`
  launches it
- **THEN** startup validation rejects the initial file, and at launch time the
  no-fallback launch primitive (`posix_spawn`/`execve`) rejects the replaced
  headerless file directly with `ENOEXEC` with zero `/bin/sh` execution

#### Scenario: Batch, PIF, or non-PE file rejected at startup and launch time on Windows
- **WHEN** on Windows `<command>` resolves at startup to a `.bat`, `.cmd`, or
  `.pif` file or a non-PE file renamed to `.exe`, OR a valid pinned `.exe` is
  replaced with non-PE contents before `restart_server` launches it
- **THEN** startup validation rejects the initial file, and launch-time
  verification and `CreateProcessW` reject the replaced non-PE file with zero
  `cmd.exe` execution

#### Scenario: Unresolvable or non-executable command fails fast at startup
- **WHEN** the user invokes `mcp-revolver -- nonexistent-binary-xyz`
- **THEN** the CLI exits non-zero at startup with a clear error on `stderr`

#### Scenario: Contradictory broad-allow and regex flags rejected at startup
- **WHEN** the user passes both `--allow-arguments` and `--arguments-regex '^--debug$'`
  (or both `--allow-envvar-assignment` and `--envvar-regex '^AGENTMUX_.*$'`)
- **THEN** the CLI exits non-zero at startup rejecting the contradictory flags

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
