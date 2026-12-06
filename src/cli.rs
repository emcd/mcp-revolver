//! CLI argument parsing, configuration validation, executable pinning,
//! and runtime override policy enforcement.

mod directory;
mod policy;
mod resolve;
mod windows_env;

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, ValueEnum};

pub use self::directory::validate_windows_cmd_safe_canonical_path;
use self::directory::{
    build_directory_policy, resolve_runtime_directory,
    resolve_working_directory,
};
pub use self::policy::{
    ArgumentsPolicy, DirectoryPolicy, EnvironmentPolicy,
    compile_full_match_regex, is_valid_env_name, is_valid_env_value,
};
use self::policy::{
    build_arguments_policy, build_environment_policy,
    parse_startup_environment,
};
use self::resolve::{
    ResolvedPrimaryCommand, resolve_and_preflight_relative_command,
    resolve_primary_executable,
};
pub use self::resolve::{
    is_ambiguous_windows_relative_path, is_strictly_absolute_windows_path,
    resolve_windows_bare_candidate_name, verify_windows_pe_file,
};
#[cfg(windows)]
pub use self::windows_env::capture_native_windows_env;
pub use self::windows_env::{
    build_windows_command_line, compare_utf16_ordinal_ignore_case,
    compare_utf16_ordinal_ignore_case_portable, eq_str_windows_env,
    eq_utf16_ordinal_ignore_case, find_utf16_env_value,
    parse_windows_env_block_utf16, quote_windows_arg,
    serialize_windows_env_block_utf16, str_to_utf16,
};
use crate::error::{Result, RevolverError};

/// Minimum permitted `--shutdown-timeout-ms` value in milliseconds.
pub const MIN_SHUTDOWN_TIMEOUT_MS: u64 = 100;

/// Minimum permitted `--startup-timeout-ms` and `--build-timeout-ms` values.
pub const MIN_PHASE_TIMEOUT_MS: u64 = 100;

/// Controls how the proxy handles SEP-2575 `server/discover` probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DiscoverMode {
    /// Forwards `server/discover`, falling back cleanly to `-32601` if a
    /// legacy child exits before replying.
    Auto,
    /// Forwards `server/discover` directly without crash-respawn fallback.
    Passthrough,
    /// Answers `server/discover` immediately with JSON-RPC `-32601`.
    Reject,
}

/// Controls when `notifications/*/list_changed` notifications are emitted
/// after a successful restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NotifyListChanged {
    /// Emits `tools/list_changed`, plus `resources`/`prompts` when advertised
    /// by the child.
    Auto,
    /// Emits `tools`, `resources`, and `prompts` `list_changed` notifications.
    Always,
    /// Suppresses all post-restart `list_changed` notifications.
    Never,
}

/// Diagnostic log verbosity for proxy `stderr` / `--log-file` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogLevel {
    /// Emits only errors.
    Error,
    /// Emits warnings and errors.
    Warn,
    /// Emits informational lifecycle events, warnings, and errors.
    Info,
    /// Emits debug traces.
    Debug,
    /// Emits verbose trace diagnostics.
    Trace,
}

impl LogLevel {
    /// Returns the `tracing_subscriber` filter string for this level.
    #[must_use]
    pub const fn as_filter_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// Raw CLI arguments parsed by `clap` before resolution and validation.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "mcp-revolver",
    version,
    about = "Restartable stdio proxy for Model Context Protocol (MCP) servers.",
    after_help = "Examples:\n  mcp-revolver -- cargo run -- --log-level info\n  mcp-revolver proxy --build-with 'cargo build' -- ./target/debug/my-server"
)]
pub struct CliArgs {
    /// Name of the injected MCP restart tool.
    #[arg(long, default_value = "restart_server")]
    pub tool_name: String,

    /// Optional shell command executed before restarting the child server.
    #[arg(long, allow_hyphen_values = true)]
    pub build_with: Option<String>,

    /// Optional startup working directory (relative to current directory or
    /// absolute).
    #[arg(short = 'C', long = "cd", visible_alias = "cwd")]
    pub cwd: Option<PathBuf>,

    /// Enables unconstrained runtime `directory` overrides on the restart tool.
    #[arg(long, conflicts_with = "cd_constraints")]
    pub allow_cd: bool,

    /// Restricts runtime `directory` overrides to paths at or below at least
    /// one constraint root (repeatable, disjunction).
    #[arg(long = "cd-constraint", conflicts_with = "allow_cd")]
    pub cd_constraints: Vec<PathBuf>,

    /// Full-match regex enabling and constraining runtime `arguments`.
    #[arg(
        long,
        allow_hyphen_values = true,
        conflicts_with = "allow_arguments"
    )]
    pub arguments_regex: Option<String>,

    /// Enables unconstrained runtime `arguments` on the restart tool.
    #[arg(long, conflicts_with = "arguments_regex")]
    pub allow_arguments: bool,

    /// Accepts named ambient environment variable(s) into a clean child env.
    #[arg(long = "inherit-envvar")]
    pub inherit_envvars: Vec<String>,

    /// Starts the child process from an empty base environment.
    #[arg(long)]
    pub clear_environment: bool,

    /// Baseline environment variable assignment (`NAME=VALUE`) for the child.
    #[arg(long = "assign-envvar")]
    pub assign_envvars: Vec<String>,

    /// Enables unconstrained runtime `environment` overrides and deletions.
    #[arg(long, conflicts_with = "envvar_regex")]
    pub allow_envvar_assignment: bool,

    /// Full-match regex enabling and constraining runtime `environment` keys.
    #[arg(
        long,
        allow_hyphen_values = true,
        conflicts_with = "allow_envvar_assignment"
    )]
    pub envvar_regex: Option<String>,

    /// SEP-2575 `server/discover` handling mode.
    #[arg(long, value_enum, default_value_t = DiscoverMode::Auto)]
    pub discover_mode: DiscoverMode,

    /// Post-restart `notifications/*/list_changed` emission policy.
    #[arg(long, value_enum, default_value_t = NotifyListChanged::Auto)]
    pub notify_list_changed: NotifyListChanged,

    /// Diagnostic log level written to `stderr` (and `--log-file` if set).
    #[arg(long, value_enum, default_value_t = LogLevel::Warn)]
    pub log_level: LogLevel,

    /// Optional file path receiving diagnostic proxy logs.
    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// Total bounded teardown timeout in milliseconds (minimum 100).
    #[arg(long, default_value_t = 5000)]
    pub shutdown_timeout_ms: u64,

    /// Bounded readiness/handshake/inventory timeout in milliseconds.
    #[arg(long, default_value_t = 15000)]
    pub startup_timeout_ms: u64,

    /// Bounded `--build-with` execution timeout in milliseconds.
    #[arg(long, default_value_t = 120_000)]
    pub build_timeout_ms: u64,

    /// Wrapped child command and default startup arguments after `--`.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

/// Parses CLI arguments, supporting both direct invocation and the optional
/// leading `proxy` subcommand alias.
///
/// # Errors
///
/// Returns `clap::Error` when argument syntax, flags, or required command
/// values are invalid.
pub fn parse_cli_args<I, T>(
    args: I,
) -> std::result::Result<CliArgs, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut collected: Vec<OsString> =
        args.into_iter().map(Into::into).collect();
    if collected.get(1).is_some_and(|arg| arg == "proxy") {
        collected.remove(1);
    }
    CliArgs::try_parse_from(collected)
}

/// Validated, immutable proxy configuration derived from [`CliArgs`].
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Raw operator-supplied command string (for diagnostics).
    pub raw_command: String,
    /// Pinned absolute path to the primary child executable (or startup
    /// resolution for an explicit relative command).
    pub resolved_command: PathBuf,
    /// Preserved operator-supplied explicit relative command subpath (such as
    /// `./target/debug/my-server`) when `<command>` contains a path separator
    /// and is not absolute; `None` for absolute and bare `PATH` commands.
    pub relative_command: Option<PathBuf>,
    /// Default startup arguments for the child process.
    pub default_args: Vec<String>,
    /// Resolved startup working directory applied to `--build-with` and child
    /// spawns when no runtime `directory` override is supplied.
    pub cwd: PathBuf,
    /// Runtime `directory` policy.
    pub directory_policy: DirectoryPolicy,
    /// Injected MCP restart tool name.
    pub tool_name: String,
    /// Optional operator pre-restart shell command.
    pub build_with: Option<String>,
    /// Runtime `arguments` policy.
    pub arguments_policy: ArgumentsPolicy,
    /// Whether the child starts from a cleared base environment.
    pub clear_environment: bool,
    /// Explicitly accepted ambient environment variable names.
    pub inherit_envvars: Vec<String>,
    /// Operator baseline environment assignments.
    pub assign_envvars: BTreeMap<String, String>,
    /// Runtime `environment` policy.
    pub environment_policy: EnvironmentPolicy,
    /// SEP-2575 `server/discover` handling mode.
    pub discover_mode: DiscoverMode,
    /// Post-restart `list_changed` notification policy.
    pub notify_list_changed: NotifyListChanged,
    /// Diagnostic log level.
    pub log_level: LogLevel,
    /// Optional diagnostic log file path.
    pub log_file: Option<PathBuf>,
    /// Bounded teardown timeout (`>= 100 ms`).
    pub shutdown_timeout: Duration,
    /// Bounded readiness/handshake/inventory timeout (`>= 100 ms`).
    pub startup_timeout: Duration,
    /// Bounded `--build-with` timeout (`>= 100 ms`).
    pub build_timeout: Duration,
}

impl ProxyConfig {
    /// Builds and validates a [`ProxyConfig`] using the process's current
    /// working directory and ambient environment.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError`] if any CLI flag, directory, regex,
    /// environment option, or primary executable fails startup validation.
    pub fn from_cli(cli: CliArgs) -> Result<Self> {
        let base_cwd = env::current_dir()?;
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;

            let native_env = windows_env::capture_native_windows_env()?;
            let ambient_path =
                windows_env::find_utf16_env_value(&native_env, "PATH")
                    .map(OsString::from_wide);
            Self::from_cli_with_startup_path(
                cli,
                &base_cwd,
                ambient_path.as_deref(),
            )
        }
        #[cfg(not(windows))]
        {
            let ambient: BTreeMap<String, String> = env::vars().collect();
            Self::from_cli_with_context(cli, &base_cwd, &ambient)
        }
    }

    /// Builds and validates a [`ProxyConfig`] against an explicit working
    /// directory and startup ambient environment map.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError`] if any CLI flag, directory, regex,
    /// environment option, or primary executable fails startup validation.
    pub fn from_cli_with_context(
        cli: CliArgs,
        base_cwd: &Path,
        ambient_env: &BTreeMap<String, String>,
    ) -> Result<Self> {
        let ambient_path = if cfg!(windows) {
            ambient_env
                .iter()
                .find(|(k, _)| eq_str_windows_env(k, "PATH"))
                .map(|(_, v)| OsStr::new(v.as_str()))
        } else {
            ambient_env.get("PATH").map(|v| OsStr::new(v.as_str()))
        };
        Self::from_cli_with_startup_path(cli, base_cwd, ambient_path)
    }

    fn from_cli_with_startup_path(
        cli: CliArgs,
        base_cwd: &Path,
        ambient_path: Option<&OsStr>,
    ) -> Result<Self> {
        validate_platform_overrides(&cli)?;
        validate_timeouts(&cli)?;
        if cli.tool_name.trim().is_empty() {
            return Err(RevolverError::InvalidConfig(
                "--tool-name must not be empty".to_string(),
            ));
        }
        let Some((raw_command, default_args)) = cli.command.split_first()
        else {
            return Err(RevolverError::InvalidConfig(
                "missing child command after '--'".to_string(),
            ));
        };
        for arg in default_args {
            if arg.contains('\0') {
                return Err(RevolverError::InvalidConfig(
                    "default arguments must not contain NUL bytes".to_string(),
                ));
            }
        }
        let require_windows_cmd_safe = cli.build_with.is_some();
        let cwd = resolve_working_directory(
            base_cwd,
            cli.cwd.as_deref(),
            require_windows_cmd_safe,
        )?;
        let directory_policy =
            build_directory_policy(cli.allow_cd, &cli.cd_constraints, &cwd)?;
        let arguments_policy =
            build_arguments_policy(cli.allow_arguments, cli.arguments_regex)?;
        let environment_policy = build_environment_policy(
            cli.allow_envvar_assignment,
            cli.envvar_regex,
        )?;
        let (inherit_envvars, assign_envvars) = parse_startup_environment(
            &cli.inherit_envvars,
            &cli.assign_envvars,
        )?;
        let assigned_path = if cfg!(windows) {
            assign_envvars
                .iter()
                .find(|(k, _)| eq_str_windows_env(k, "PATH"))
                .map(|(_, v)| OsStr::new(v.as_str()))
        } else {
            assign_envvars.get("PATH").map(|v| OsStr::new(v.as_str()))
        };
        let startup_path = assigned_path.or(ambient_path);
        let ResolvedPrimaryCommand {
            resolved_command,
            relative_command,
        } = resolve_primary_executable(raw_command, &cwd, startup_path)?;
        let clear_environment =
            cli.clear_environment || !inherit_envvars.is_empty();
        Ok(Self {
            raw_command: raw_command.clone(),
            resolved_command,
            relative_command,
            default_args: default_args.to_vec(),
            cwd,
            directory_policy,
            tool_name: cli.tool_name,
            build_with: cli.build_with,
            arguments_policy,
            clear_environment,
            inherit_envvars,
            assign_envvars,
            environment_policy,
            discover_mode: cli.discover_mode,
            notify_list_changed: cli.notify_list_changed,
            log_level: cli.log_level,
            log_file: cli.log_file,
            shutdown_timeout: Duration::from_millis(cli.shutdown_timeout_ms),
            startup_timeout: Duration::from_millis(cli.startup_timeout_ms),
            build_timeout: Duration::from_millis(cli.build_timeout_ms),
        })
    }

    /// Resolves and authorizes the effective working directory for a restart.
    ///
    /// When `runtime_dir` is `None`, returns the resolved startup working
    /// directory statelessly (without re-checking `--cd-constraint`). When
    /// `Some(raw)` is supplied, enforces `--allow-cd` / `--cd-constraint`,
    /// resolves relative paths against the fixed startup working directory,
    /// canonicalizes before containment checks, and on Windows enforces exact
    /// `cmd.exe` working-directory translation when `--build-with` is
    /// configured.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::PolicyViolation`] if runtime directory
    /// overrides are disabled, the path is invalid or missing, canonical
    /// containment fails, or Windows `--build-with` cannot safely run in the
    /// directory.
    pub fn resolve_directory(
        &self,
        runtime_dir: Option<&str>,
    ) -> Result<PathBuf> {
        resolve_runtime_directory(
            &self.directory_policy,
            &self.cwd,
            runtime_dir,
            self.build_with.is_some(),
        )
    }

    /// Selects and preflight-validates the primary child executable for a
    /// restart after any `--build-with` completes and before stopping the live
    /// child.
    ///
    /// - For absolute and bare `PATH`-resolved commands (`relative_command` is
    ///   `None`), returns the startup-pinned `resolved_command` unchanged.
    /// - For explicit relative commands (`relative_command` is `Some(rel)`),
    ///   retains `resolved_command` when `directory_overridden` is `false`
    ///   (omitted or `null` `directory`) or resolves `rel` against
    ///   `effective_cwd` when `directory_overridden` is `true`, and runs
    ///   platform executable preflight on that selected path in both cases.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::InvalidExecutable`] when the selected relative
    /// executable is missing, not executable, or fails platform magic / PE
    /// header verification.
    pub fn resolve_command_for_directory(
        &self,
        effective_cwd: &Path,
        directory_overridden: bool,
    ) -> Result<PathBuf> {
        resolve_and_preflight_relative_command(
            &self.raw_command,
            &self.resolved_command,
            self.relative_command.as_deref(),
            effective_cwd,
            directory_overridden,
        )
    }

    /// Resolves and authorizes the argument vector for a child launch.
    ///
    /// When `runtime_args` is `None`, returns the startup default arguments.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::PolicyViolation`] if runtime arguments are
    /// disabled, contain disallowed bytes/whitespace, or fail the regex.
    pub fn resolve_arguments(
        &self,
        runtime_args: Option<&[String]>,
    ) -> Result<Vec<String>> {
        policy::resolve_arguments(
            &self.arguments_policy,
            &self.default_args,
            runtime_args,
        )
    }

    /// Resolves and authorizes the materialized child environment for a child
    /// launch.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::PolicyViolation`] if runtime environment
    /// overrides are disabled, contain invalid variable names or values, or
    /// fail `--envvar-regex`.
    pub fn resolve_environment(
        &self,
        ambient: &BTreeMap<String, String>,
        runtime_env: Option<&BTreeMap<String, Option<String>>>,
    ) -> Result<BTreeMap<String, String>> {
        policy::resolve_environment(
            self.clear_environment,
            &self.inherit_envvars,
            &self.assign_envvars,
            &self.environment_policy,
            ambient,
            runtime_env,
        )
    }

    /// Resolves and authorizes the materialized Windows child environment
    /// directly over native ordered UTF-16 `(name, value)` entries without
    /// UTF-8 conversion.
    ///
    /// # Errors
    ///
    /// Returns [`RevolverError::PolicyViolation`] if runtime environment
    /// overrides are disabled, contain invalid variable names or values,
    /// contain equivalent conflicting keys, or fail `--envvar-regex`.
    pub fn resolve_windows_environment_utf16(
        &self,
        native_ambient: &[(Vec<u16>, Vec<u16>)],
        runtime_env: Option<&[(String, Option<String>)]>,
    ) -> Result<Vec<(Vec<u16>, Vec<u16>)>> {
        policy::resolve_windows_environment_utf16(
            self.clear_environment,
            &self.inherit_envvars,
            &self.assign_envvars,
            &self.environment_policy,
            native_ambient,
            runtime_env,
        )
    }
}

/// Validates startup `--inherit-envvar` and `--assign-envvar` arguments using
/// Windows UTF-16 ordinal case-insensitive equivalence regardless of host OS.
///
/// # Errors
///
/// Returns [`RevolverError::InvalidConfig`] on invalid syntax, invalid
/// variable names/values, duplicate names, or case-insensitive collisions.
pub fn validate_windows_startup_environment(
    raw_inherits: &[String],
    raw_assigns: &[String],
) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    policy::parse_startup_environment_with_mode(
        raw_inherits,
        raw_assigns,
        true,
    )
}

fn validate_platform_overrides(cli: &CliArgs) -> Result<()> {
    #[cfg(not(any(unix, windows)))]
    {
        if cli.allow_arguments
            || cli.arguments_regex.is_some()
            || cli.allow_envvar_assignment
            || cli.envvar_regex.is_some()
            || cli.allow_cd
            || !cli.cd_constraints.is_empty()
        {
            return Err(RevolverError::InvalidConfig(
                "runtime argument, environment, and directory overrides are \
                 only supported on Unix and Windows platforms"
                    .to_string(),
            ));
        }
    }
    #[cfg(any(unix, windows))]
    let _ = cli;
    Ok(())
}

fn validate_timeouts(cli: &CliArgs) -> Result<()> {
    if cli.shutdown_timeout_ms < MIN_SHUTDOWN_TIMEOUT_MS {
        return Err(RevolverError::InvalidConfig(format!(
            "--shutdown-timeout-ms must be at least \
             {MIN_SHUTDOWN_TIMEOUT_MS} ms"
        )));
    }
    if cli.startup_timeout_ms < MIN_PHASE_TIMEOUT_MS {
        return Err(RevolverError::InvalidConfig(format!(
            "--startup-timeout-ms must be at least {MIN_PHASE_TIMEOUT_MS} ms"
        )));
    }
    if cli.build_timeout_ms < MIN_PHASE_TIMEOUT_MS {
        return Err(RevolverError::InvalidConfig(format!(
            "--build-timeout-ms must be at least {MIN_PHASE_TIMEOUT_MS} ms"
        )));
    }
    Ok(())
}
