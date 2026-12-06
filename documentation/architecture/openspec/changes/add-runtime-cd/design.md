## Context

`mcp-revolver` 0.2.0 supports Linux, macOS, and Windows (`x86_64` and `arm64`)
with stateless opt-in runtime `arguments` (`--allow-arguments` /
`--arguments-regex`) and `environment` (`--allow-envvar-assignment` /
`--envvar-regex`) overrides on `restart_server`, while the working directory is
currently fixed at startup via `--cwd <DIR>`.

During agentic development with Git worktrees or sibling checkouts, developers
need to switch the wrapped server (and its pre-restart `--build-with` command)
into another directory without restarting the upstream MCP client session. This
design introduces `-C` / `--cd` (retaining `--cwd` as a visible alias),
mutually exclusive `--allow-cd` / repeatable `--cd-constraint <PATH>`, and a
stateless optional `directory` parameter on `restart_server`.

## Goals / Non-Goals

**Goals:**
- Provide symmetric CLI ergonomics with existing runtime override gates:
  `-C` / `--cd` (visible alias `--cwd`) for startup working directory;
  mutually exclusive `--allow-cd` (unconstrained) vs. repeatable
  `--cd-constraint <PATH>` (disjunction of canonicalized allowed roots, with
  `--cd-constraint .` expressing "at startup `cwd` or below").
- Enforce canonicalized (`std::fs::canonicalize`) component-wise
  `Path::starts_with` containment checks before `--build-with` or child
  teardown so `..` traversal and symlinks cannot escape constraint roots.
- Keep `directory` strictly stateless (omitting or passing `null` reverts to
  startup `cwd`; relative runtime `directory` values resolve against the fixed
  startup `cwd`, never against a previous restart's directory).
- Execute `--build-with` in the validated effective `directory`, then
  re-resolve and validate explicit relative `<command>` paths against that
  effective `directory` before stopping the live child, while keeping absolute
  and bare `PATH`-resolved commands permanently startup-pinned.
- Handle Windows path semantics cleanly by distinguishing native child `cwd`
  support from `--build-with` (`cmd.exe`) shell `cwd` support: reject ambiguous
  drive-relative / drive-less root-relative paths, canonicalize for containment
  checks, translate safe standard drive paths to exact `cmd.exe`-compatible
  paths, and fail closed (at startup and runtime) whenever `--build-with` is
  configured with a directory `cmd.exe` cannot reliably use.

**Non-Goals:**
- Changing the proxy's own process working directory (`std::env::set_current_dir`
  is never called; working directories are passed per-spawn to `ProxyRuntime`).
- Supporting non-existent runtime directories or automatically creating
  directories on `restart_server`.
- Allowing the client to supply or change the primary executable name or
  relative command subpath; `<command>` remains exclusively operator-owned.
- Sandboxing `--build-with` or child filesystem access after launch (changing
  the process's initial working directory is not a chroot/sandbox; outer
  confinement remains the job of containers/sandboxes such as `cistella`).

## Decisions

### 1. Symmetric Flag Grammar (`-C`/`--cd`/`--cwd`, `--allow-cd`, `--cd-constraint`)

**Decision:**
- Rename `CliArgs.cwd` CLI spelling to `#[arg(short = 'C', long = "cd", visible_alias = "cwd")]`
  (conflict-free: `mcp-revolver` currently defines no short flags).
- Add `--allow-cd` (`bool`, conflicts with `--cd-constraint`) enabling
  unconstrained runtime `directory`.
- Add repeatable `--cd-constraint <PATH>` (`Vec<PathBuf>`, conflicts with
  `--allow-cd`) enabling runtime `directory` restricted to existing directories
  whose canonical path lies at or below at least one canonicalized constraint
  root (disjunction).
- Resolve relative `--cd-constraint <PATH>` entries against the resolved
  startup working directory (`cwd`), not against the invoking process's raw
  `current_dir()`. This guarantees `-C /work/repo --cd-constraint .` always
  constrains to `/work/repo` even when an MCP client launches `mcp-revolver`
  from `$HOME` or `/`.
- Symmetric with `--arguments-regex` and `--envvar-regex`, `--cd-constraint`
  is a **runtime-only** boundary and does not constrain startup `-C`/`--cd`/`--cwd`.

**Alternatives considered:**
- Making `--allow-cd` alone mean "at `cwd` or below": rejected because it
  inverts the meaning of `--allow-*` relative to `--allow-arguments` and
  `--allow-envvar-assignment`, misses sibling Git worktrees (`../wt2`), and
  leaves no way to express cross-drive unconstrained `cd` on Windows. Using
  `--cd-constraint .` already expresses "at `cwd` or below" concisely.
- Resolving relative `--cd-constraint` against process `current_dir()`:
  rejected because `-C /work/repo --cd-constraint .` would silently constrain
  to the MCP client's ambient startup directory instead of `/work/repo`.

### 2. Canonicalized Containment Check & Windows `cmd.exe`-Safe Spawn Path

**Decision:**
- Represent the runtime directory policy as:
  ```rust
  pub enum DirectoryPolicy {
      Disabled,
      Unconstrained,
      Constrained(Vec<PathBuf>), // canonicalized existing directory roots
  }
  ```
- At startup (for each `--cd-constraint`) and at restart (for runtime
  `directory`):
  1. Reject empty strings, NUL bytes (`\0`), and on Windows ambiguous
     drive-relative or drive-less root-relative paths (`C:foo`, `\foo`) via
     `is_ambiguous_windows_relative_path`.
  2. Resolve relative paths against the fixed startup `cwd` (never against a
     prior restart's directory).
  3. Verify `fs::metadata(&candidate)?.is_dir()` and canonicalize with
     `fs::canonicalize(&candidate)`.
  4. In `DirectoryPolicy::Constrained(roots)`, require
     `roots.iter().any(|root| canonical.starts_with(root))`. Because Rust's
     `Path::starts_with` matches whole path components, `/work/app-other` never
     matches `/work/app`, and `fs::canonicalize` resolves `..`, symlinks, and
     Windows on-disk letter casing before comparison.
- **Windows child `cwd` vs. `--build-with` (`cmd.exe`) shell `cwd`:**
  `std::fs::canonicalize` on Windows returns verbatim extended-length paths
  (`\\?\X:\...` or `\\?\UNC\server\share\...`). While verbatim paths are ideal
  for canonical containment checks, `cmd.exe` (used by `--build-with`) cannot
  start in UNC paths or verbatim `\\?\` paths and silently falls back to
  `%SystemRoot%`. Separate the two contracts explicitly:
  - **Safe exact de-verbatimization (`windows_cmd_safe_cwd(canonical)`):**
    Succeeds only when `canonical` is a local drive verbatim path
    `\\?\X:\...` (ASCII drive letter, never `\\?\UNC\...`), its stripped
    `X:\...` form is `< 248` UTF-16 code units (leaving room below Windows's
    `MAX_PATH` current-directory limit), contains no `.` or `..` components,
    has no component ending in ASCII space or `.` (which Win32 standard path
    parsing silently trims), has no reserved DOS device name component (`CON`,
    `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, with or without
    extension), and round-trips identically under `fs::canonicalize(&stripped)
    == canonical` (proving exact directory preservation).
  - **When `--build-with` is configured on Windows:** Both startup
    `-C`/`--cd`/`--cwd` and any runtime `directory` MUST pass
    `windows_cmd_safe_cwd`. Unsupported forms (UNC paths, overlong paths, or
    paths failing exact round-trip translation) MUST fail closed — exiting
    non-zero at startup or returning `isError: true` in the `validation` phase
    at restart before `cmd.exe` is ever launched and without stopping the live
    child.
  - **Native PE child `cwd` on Windows (when `--build-with` is not
    configured):** Still uses the de-verbatimized standard drive path whenever
    `windows_cmd_safe_cwd` succeeds (for ergonomics with child tools), and may
    retain the canonical verbatim path for native `CreateProcessW` launches
    when de-verbatimization is not applicable (since `CreateProcessW` on a
    native PE `.exe` does not invoke `cmd.exe` fallback).
- **Delegated authority & validation-time boundary:**
  Enabling `--allow-cd` or `--cd-constraint` delegates execution-location
  choice to the MCP client: `--build-with` and the child process will load
  build manifests, scripts, configs, and relative arguments from the selected
  directory even when the primary `<command>` remains startup-pinned.
  `--cd-constraint` restricts only the initial working directory at validation
  time — it does not restrict which external files `--build-with` or the child
  reads after launch, and it is a validation-time check rather than a
  TOCTOU-free lock against concurrent filesystem mutations (including mutations
  occurring while `--build-with` executes or before child launch).

**Alternatives considered:**
- Lexical `..` normalization without `fs::canonicalize`: rejected because a
  symlink inside an allowed root pointing to `/etc` would bypass lexical checks.
- Requiring absolute paths for runtime `directory`: rejected because relative
  paths resolved against fixed startup `cwd` (e.g., `../wt2`) are ergonomic for
  worktrees and equally safe once canonicalized before containment checks.

### 3. Explicit Relative `<command>` Re-Resolution vs. Startup Pinning

**Decision:**
- Classify `<command>` once at startup in `src/cli/resolve.rs`:
  - **Pinned** (`absolute` path or bare `PATH`-resolved name): resolved once at
    startup to an absolute path and permanently pinned for all launches.
  - **Relative** (explicit relative path containing a path separator, e.g.,
    `./target/debug/my-server` or `bin\server.exe`): validated against startup
    `cwd` at startup (`resolved_command` stores the startup-resolved absolute
    path for initial launch and backwards-compatible inspection), AND its
    relative subpath is stored (`relative_command: Option<PathBuf>`).
- During `restart_server`:
  1. **Validation phase (live child untouched):** Parse input, validate
     `arguments`, `environment`, and `directory` (including `--cd-constraint`).
  2. **Optional `--build-with` phase (live child untouched):** Run
     `--build-with` with the validated effective `directory` as its `cwd`.
  3. **Post-build executable selection and preflight (live child still
     untouched):**
     - If `relative_command` is `Some(rel)`:
       - When `directory` is supplied (explicit runtime override), select
         `normalize_absolute_path(&effective_dir.join(rel))` and verify strict
         absoluteness.
       - When `directory` is omitted or `null`, retain the startup-selected
         path (`self.config.resolved_command`).
       - In **both** cases (omitted/`null` and explicit `directory` override),
         run `verify_executable_file` (Unix ELF/Mach-O/`#!` + executable bit;
         Windows `.exe` + PE header) on that selected path **before** stopping
         the live child; if missing or invalid, fail in the `"validation"`
         phase (`isError: true`, `backend.running: true`) without tearing down
         the running child.
       - **Operator-relative paths resolving outside `directory` / constraint
         root:** Explicit relative `<command>` paths are operator-owned CLI
         inputs, never client-supplied. If the operator intentionally passes a
         parent-traversing relative `<command>` (such as `../shared/bin/server`),
         resolving it outside the selected `directory` or `--cd-constraint` root
         is **permitted** as documented operator-owned behavior (still subject to
         full executable/PE validation before teardown). Operators wanting the
         resolved binary confined beneath the selected directory should use a
         downward relative path such as `./target/debug/my-server`.
     - If `relative_command` is `None` (absolute `<command>` or bare
       `PATH`-resolved name), path selection is unchanged: continue using the
       startup-pinned `self.config.resolved_command` directly (with existing
       launch-time no-shell / PE checks intact).
  4. **Teardown & spawn phase:** Stop old child and spawn replacement using the
     resolved executable and effective `directory` via existing `ProxyRuntime`
     methods (zero `ProxyRuntime` trait signature changes required).
  5. **Success payload:** Echo `"directory": effective_cwd.display().to_string()`
     alongside `"arguments"`.

**Alternatives considered:**
- Always pinning `<command>` to startup `cwd`: rejected because
  `--build-with 'cargo build' -- ./target/debug/my-server` with
  `directory: "../wt2"` would build `wt2`'s binary and then silently launch the
  old worktree's binary.
- Re-resolving `<command>` *before* `--build-with`: rejected because in a fresh
  Git worktree `./target/debug/my-server` may not exist until `--build-with`
  builds it.
- Re-resolving bare `PATH` commands: rejected because runtime `directory` must
  never hijack bare command resolution (`python3`, `cargo`).

### 4. Protocol Schema & Public Library Surface

**Decision:**
- Extend `RestartToolInput` (`src/protocol.rs`) with
  `pub directory: Option<String>` (parsing `"directory"` as `null` -> `None`,
  string -> `Some(s)`, other types -> `PolicyViolation`; duplicate `"directory"`
  keys in `params.arguments` are already rejected by `src/protocol/intake.rs`).
- Add `allow_directory: bool` to `build_restart_tool` (or add a clean
  `RestartToolOptions` / `allow_directory` parameter — `mcp-revolver` is pre-1.0
  `0.2.x`; updating `build_restart_tool` with `allow_directory: bool` keeps the
  API minimal and symmetric with `allow_arguments` and `allow_environment`).
- Expose `DirectoryPolicy` and `ProxyConfig.directory_policy` /
  `ProxyConfig::resolve_directory` / `ProxyConfig::resolve_command_for_directory`
  alongside existing `ArgumentsPolicy` and `EnvironmentPolicy`. `ProxyRuntime`
  already accepts `executable: &Path` and `cwd: &Path` on every method and
  needs no trait changes.

## Risks / Trade-offs

- **[Risk] Delegated execution-location authority and validation-time TOCTOU** →
  Mitigation: Document explicitly in specs and `documentation/usage.md` that
  allowing runtime `directory` opts into trusting code, build files, and
  scripts loaded from allowed directories even when `<command>` is pinned, that
  `--cd-constraint` constrains only the initial working directory (not a
  filesystem sandbox), and that canonical containment is a validation-time
  check (not proof against subsequent path/symlink mutations occurring during
  `--build-with` or before launch). Preserve early directory rejection before
  `--build-with` and post-build executable validation before stopping the live
  child.
- **[Risk] Windows `cmd.exe` rejecting UNC or verbatim `\\?\` working directory paths and silently falling back to `%SystemRoot%`** →
  Mitigation: Separate native child `cwd` support from `--build-with` shell
  `cwd` support; require exact round-trip `windows_cmd_safe_cwd` translation
  whenever `--build-with` is configured on Windows (failing closed at startup
  and in `restart_server` validation before running `cmd.exe` or stopping the
  live child), and verify both positive (`--build-with` runs in target
  directory) and negative (unsupported Windows build `cwd` fails closed without
  running `cmd.exe` or stopping the child) behavior in native Windows CI tests.
- **[Risk] Explicit relative `<command>` executing a different binary in another worktree** →
  Mitigation: This is the intended worktree behavior, explicitly gated behind
  opt-in `--allow-cd` / `--cd-constraint`, limited to operator-chosen relative
  subpaths, and subject to full Unix executable/magic and Windows `.exe`/PE
  pre-launch checks; bare `PATH` and absolute commands remain startup-pinned.
- **[Risk] Minor pre-1.0 Rust library API change (`build_restart_tool` signature and `ProxyConfig` / `RestartToolInput` public fields)** →
  Mitigation: Document clearly in `CHANGELOG.md`; CLI surface remains 100%
  backwards-compatible (`--cwd` preserved as visible alias for `-C`/`--cd`).
