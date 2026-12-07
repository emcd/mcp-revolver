# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.2] - 2026-12-07

### Fixed

- Included `"resultType": "complete"` on all `restart_server` `tools/call`
  (`CallToolResult`) responses (success, validation/build/spawn/readiness/inventory
  errors, duplicate-key refusals, concurrent-restart refusals, and
  `TeardownUnconfirmed` refusals) when the active MCP protocol revision is
  `2026-07-28` or later, while omitting `resultType` for earlier revisions.
- Rejected stateless `restart_server` calls that explicitly declare a protocol
  revision outside `server/discover` `supportedVersions` with MCP
  `UnsupportedProtocolVersionError` (`-32022`) before any restart side effects,
  preserving the live child and retaining fallback behavior when `_meta` is
  omitted.

### Added

- Added non-breaking helpers `MCP_RESULT_TYPE_PROTOCOL_VERSION`,
  `ERR_UNSUPPORTED_PROTOCOL_VERSION`, `is_iso_protocol_version`,
  `protocol_version_requires_tool_result_type`,
  `build_tool_call_response_with_result_type`, and
  `build_unsupported_protocol_version_error` in `mcp_revolver::protocol`.

## [0.3.1] - 2026-12-07

### Fixed

- Fixed SEP-2575 stateless MCP `tools/list` inventory scans returning JSON-RPC
  `-32602` on strict stateless servers by deriving a single coherent
  per-scan `params._meta` (`io.modelcontextprotocol/protocolVersion`,
  `io.modelcontextprotocol/clientCapabilities`, and optional
  `io.modelcontextprotocol/clientInfo` from the triggering operational request,
  or minimal discovery/child-accepted version with empty capabilities `{}`),
  preventing rejected/unsupported versions or omitted fields from poisoning
  later scans, without leaking per-request keys like `progressToken` or
  altering stateful `initialize` sessions.

## [0.3.0] - 2026-12-06

### Added

- Renamed the startup working directory option to `-C` / `--cd <DIR>` while
  retaining `--cwd <DIR>` as a visible backwards-compatible alias.
- Added opt-in, stateless runtime working directory switching via mutually
  exclusive `--allow-cd` and repeatable `--cd-constraint <PATH>` (disjunction of
  canonicalized roots; relative roots resolve against resolved `-C`/`--cd`),
  exposing optional `directory: string` on `restart_server` only when enabled,
  resolving relative values against the fixed startup working directory,
  rejecting `..` traversal, symlink escapes, empty/NUL/ambiguous Windows
  drive-relative paths, and duplicate raw-frame `directory` keys before
  `--build-with` or child teardown, and echoing resolved `directory` in
  successful restart payloads.
- Added post-build / pre-teardown executable selection and platform preflight
  for explicit relative `<command>` paths (retaining startup path selection when
  `directory` is omitted or `null` and re-resolving against `directory` when
  explicitly supplied, preserving the live child on failure while keeping
  absolute and bare `PATH`-resolved commands permanently startup-pinned).
- Added Windows `cmd.exe` working-directory compatibility verification
  (`validate_windows_cmd_safe_canonical_path` / round-trip de-verbatimization),
  failing closed at startup and runtime before launching `cmd.exe` or tearing
  down the live child when `--build-with` is configured with an unsupported
  shell path (UNC, `>= 248` UTF-16 code units, reserved DOS device names, or
  trailing space/dot segments), while allowing native PE child launches without
  `--build-with` to retain canonical verbatim paths.
- Added `DirectoryPolicy`, `ProxyConfig::resolve_directory`,
  `ProxyConfig::resolve_command_for_directory`, and
  `validate_windows_cmd_safe_canonical_path` to `mcp_revolver::cli`.

### Changed

- Pre-1.0 library API: `mcp_revolver::protocol::build_restart_tool` now accepts
  `allow_directory: bool`, and `CliArgs`, `ProxyConfig`, and `RestartToolInput`
  include runtime directory policy/override fields.

## [0.2.0] - 2026-12-06

### Added

- Native Windows support (`x86_64-pc-windows-msvc` and
  `aarch64-pc-windows-msvc` on Windows 10 / 11 / Server 2019+) via private,
  non-inheritable Win32 Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`),
  atomic `PROC_THREAD_ATTRIBUTE_JOB_LIST` + stdio-only
  `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` creation (failing closed with typed spawn
  refusal on incompatible enclosing Jobs or attribute-list errors),
  handle-only teardown with bounded read-only `QueryInformationJobObject`
  (`ActiveProcesses == 0`) confirmation, and DACL-protected
  (`D:P(A;;GA;;;<user-sid>)`), peer-PID-verified IOCP named pipes.
- Windows native PE `.exe` primary executable pinning (rejecting `.bat`,
  `.cmd`, `.pif`, `.ps1`, `.vbs`, and `.js` wrappers) with diagnostic PE header
  verification (`MZ` + `PE\0\0`) and standard MSVC / `CommandLineToArgvW`
  command-line quoting.
- Windows `--build-with` support via pinned system `cmd.exe`
  (`GetSystemDirectoryW` + `\cmd.exe`, `/d /s /c`) in its own private Job
  Object inheriting the proxy's native ambient environment unchanged.
- Native ordered UTF-16 Windows ambient environment capture
  (`GetEnvironmentStringsW`, preserving Unicode variable names, unpaired
  surrogates, and `=X:` drive-cwd entries without UTF-8 conversion),
  `CompareStringOrdinal`-based case-insensitive equivalence/sorting, and
  event-specific Windows console shutdown handling (`Ctrl-C` / `Ctrl-Break`
  graceful teardown; best-effort `CTRL_CLOSE_EVENT` / `CTRL_SHUTDOWN_EVENT`
  early trigger backed by kernel `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
- Single-pass duplicate-aware JSON-RPC client frame intake refusing repeated
  decoded JSON keys (including JSON escape equivalents and ambiguous enclosing
  fields) and Windows equivalent-case runtime environment conflicts fail-closed
  while leaving the live child untouched.

### Changed

- Startup CLI environment validation now also rejects duplicate
  `--assign-envvar` names (case-sensitively on Unix and UTF-16 ordinal
  case-insensitively on Windows).

### Fixed

- Fixed intermittent macOS post-reap `kill(-pgid, 0)` `EPERM` races during
  process-group teardown by observing `KERN_PROC_PGRP` drain while the unreaped
  leader still pins the process group (bounded within half the remaining
  teardown budget, failing closed to `Unknown` on error/cutoff/layout mismatch,
  and keeping final `ESRCH`-only reap confirmation unchanged).

## [0.1.0] - 2026-12-02

### Added

- Raw JSON-RPC 2.0 newline-delimited stdio MCP proxy (`mcp-revolver` binary
  and `mcp_revolver` library) with direct and `proxy` subcommand invocations.
- Adaptive SEP-2575 `server/discover` bridging (`--discover-mode
  auto|passthrough|reject`), including transparent child respawn and `-32601`
  fallback when a legacy `rmcp` 1.x server exits on probe, alongside stateful
  `initialize` + `notifications/initialized` replay and version/capability
  non-regression verification.
- Injected `restart_server` MCP tool (`--tool-name`) with epoch-checked full
  paginated `tools/list` inventory reservation, collision refusal (`-32603`),
  page-1-only injection, tool-set diffing, and `--notify-list-changed`
  notification emission.
- Optional `--build-with` pre-restart build runner with bounded 8 KiB output
  tail, `--build-timeout-ms`, ambient-env execution, and live-child
  preservation on failure or timeout.
- Startup primary-executable absolute path pinning, verified no-fallback Unix
  `execve(2)` launching, Cistella-style `--clear-environment` /
  `--inherit-envvar` / `--assign-envvar` child environment controls, and
  stateless opt-in runtime `arguments` / `environment` overrides with
  mutually exclusive `--arguments-regex` / `--allow-arguments` and
  `--envvar-regex` / `--allow-envvar-assignment` flags.
- Identity-anchored Unix process-group ownership (`AnchoredActive` /
  `RetiredReapOnly` / `Reaped`), single-budget 40/40/20
  `--shutdown-timeout-ms` teardown, crash-resilient `Stopped` state with
  buffered reply draining, and terminal `TeardownUnconfirmed` latching exiting
  `124`.
- Explicit resource bounds (`16 MiB` frame cap, `256`-frame bounded channels,
  `1024` max in-flight requests, `64`-page / `4096`-tool inventory caps) and
  strict `stdout` JSON-RPC purity (`stderr` / `--log-file` diagnostics).
