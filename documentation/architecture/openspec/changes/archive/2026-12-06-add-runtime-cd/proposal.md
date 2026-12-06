## Why

During active development with Git worktrees or sibling project checkouts, switching a wrapped MCP server to another working directory currently requires editing the MCP client configuration and restarting the entire client session. Adding opt-in runtime working-directory overrides to `restart_server` — with canonicalized root-containment constraints — unlocks live cross-worktree testing and builds within a single client session while preserving `mcp-revolver`'s fail-closed default security posture.

## What Changes

- Rename the primary startup working-directory CLI option to `-C` / `--cd <DIR>` while preserving `--cwd <DIR>` as a visible backwards-compatible alias.
- Add mutually exclusive runtime working-directory policy flags symmetric with `--allow-arguments`/`--arguments-regex` and `--allow-envvar-assignment`/`--envvar-regex`:
  - `--allow-cd`: enables unconstrained runtime `directory` overrides on `restart_server`.
  - `--cd-constraint <PATH>` (repeatable, disjunction): enables runtime `directory` overrides restricted to existing directories whose canonicalized path lies at or below at least one canonicalized constraint root (supporting `--cd-constraint .` for "at startup `cwd` or below").
  - Neither flag set: runtime `directory` stays disabled by default (refused fail-closed with `isError: true`, leaving the live child untouched).
  - Symmetric with `--arguments-regex` and `--envvar-regex`, `--cd-constraint` is a **runtime-only** boundary and does not constrain startup `-C`/`--cd`/`--cwd` or the default when `directory` is omitted.
- Extend `restart_server` tool schema and execution:
  - Expose optional `directory` (`string`) in `restart_server` `inputSchema` only when `--allow-cd` or `--cd-constraint` is configured, and echo resolved `directory` in successful restart tool results.
  - Resolve relative runtime `directory` values against the **fixed startup working directory** (stateless; omitting `directory` always reverts to startup `cwd`), rejecting NUL bytes and (on Windows) ambiguous drive-relative / drive-less root-relative paths, canonicalizing before component-wise `Path::starts_with` containment verification, and failing closed in the `validation` phase before running `--build-with` or touching the live child.
  - Separate native child working-directory support from Windows `--build-with` (`cmd.exe`) shell working-directory support: when `--build-with` is configured on Windows, reject any startup or runtime directory whose canonical path cannot be safely translated to an exact `cmd.exe`-compatible local drive path (such as UNC paths or overlong/verbatim-only paths) fail-closed before launching `cmd.exe` or touching the live child, rather than letting `cmd.exe` fall back to `%SystemRoot%`.
  - Execute `--build-with` (when configured) and the replacement child in the validated effective `directory`. Document explicitly that enabling runtime `directory` delegates execution-location authority (trusting build inputs, configs, and scripts loaded from allowed directories even when `<command>` stays pinned), that canonical containment is a validation-time check (not a filesystem sandbox or TOCTOU lock across `--build-with`), and that operator-supplied relative `<command>` paths containing `..` are permitted as operator-owned paths.
  - For explicit relative `<command>` paths containing a path separator (for example `./target/debug/my-server`), select the startup-resolved path when `directory` is omitted/`null` or re-resolve against the validated `directory` when supplied, and in **both** cases preflight-validate the selected executable **after** any `--build-with` succeeds and **before** stopping the live child (so a fresh worktree can build its binary first and a missing/invalid binary leaves the live child untouched whether `directory` was omitted/`null` or explicitly supplied). Absolute `<command>` paths and bare `PATH`-resolved commands remain strictly startup-pinned without changing selection.

## Capabilities

### New Capabilities
- None.

### Modified Capabilities
- `cli-interface`: Add `-C` / `--cd` (with `--cwd` visible alias), mutually exclusive `--allow-cd` and repeatable `--cd-constraint <PATH>` startup flags, canonicalized startup constraint validation, unsupported-platform fail-closed gating for runtime directory flags, and explicit startup-pinning vs. runtime relative-command resolution semantics.
- `server-lifecycle`: Add stateless opt-in `directory` override on `restart_server` (schema exposure, validation before `--build-with` or child teardown, canonicalized symlink/traversal-proof containment checks, `--build-with` execution in the effective `directory`, post-build pre-teardown re-resolution of explicit relative `<command>` paths, and `directory` echoed in the restart result).

## Impact

- **CLI & config (`src/cli.rs`, `src/cli/policy.rs`, `src/cli/resolve.rs`):** `CliArgs`, `DirectoryPolicy`, `CommandSpec` (distinguishing startup-pinned absolute/bare commands from explicit relative path commands), `ProxyConfig::resolve_directory` / `resolve_command_for_directory`, and Windows `cmd.exe`-safe working-directory path normalization alongside canonical containment checks.
- **Protocol (`src/protocol.rs`):** `build_restart_tool` conditional `directory` schema property, `RestartToolInput.directory`, and `parse_restart_tool_input` validation (duplicate `directory` keys are already caught by `src/protocol/intake.rs`).
- **Proxy coordinator (`src/proxy.rs`, `src/proxy/restart.rs`, `src/build.rs`):** Validate `directory` in `validation` phase before `--build-with`, run `--build-with` in the effective directory, re-resolve/validate explicit relative `<command>` before stopping the live child, pass effective directory & executable to `ProxyRuntime::spawn_child*`, and echo `directory` in the success payload.
- **Library API compatibility:** `ProxyRuntime` / `build_restart_tool` / `ProxyConfig` public signatures (check exact public surface in `design.md` for minimal backwards-compatible additions or explicit breaking notes).
- **Tests & Docs:** Portable unit tests, Unix & Windows integration tests (worktree switch, symlink escape, `..` traversal, relative `<command>` build-then-run, bare/absolute command pinning, Windows verbatim/drive-relative checks), `README.md`, `documentation/usage.md`, and `CHANGELOG.md`.
