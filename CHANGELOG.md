# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
