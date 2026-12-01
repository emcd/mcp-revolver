//! Typed error hierarchy for `mcp-revolver`.

use std::io;
use std::path::PathBuf;

/// Represents errors returned by `mcp-revolver` configuration, protocol,
/// build, process-lifecycle, and proxy operations.
#[derive(Debug, thiserror::Error)]
pub enum RevolverError {
    /// Indicates invalid CLI arguments or conflicting options.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Indicates a working directory does not exist or is not a directory.
    #[error("working directory is invalid: {path} ({reason})")]
    InvalidWorkingDirectory {
        /// The supplied or resolved path.
        path: PathBuf,
        /// Human-readable reason for rejection.
        reason: String,
    },

    /// Indicates the primary child executable could not be resolved or is not
    /// an admissible executable format.
    #[error("invalid primary executable '{command}': {reason}")]
    InvalidExecutable {
        /// The raw command string supplied by the operator.
        command: String,
        /// Human-readable reason for rejection.
        reason: String,
    },

    /// Indicates invalid regular expression syntax in a CLI policy flag.
    #[error("invalid regex for {flag}: {source}")]
    InvalidRegex {
        /// The CLI flag name (such as `--arguments-regex`).
        flag: &'static str,
        /// Underlying regex compilation error.
        #[source]
        source: regex::Error,
    },

    /// Indicates a runtime override (`arguments` or `environment`) was
    /// rejected by policy validation.
    #[error("policy validation failed: {0}")]
    PolicyViolation(String),

    /// Indicates a JSON-RPC framing or protocol violation.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// Indicates a child or build process failed to spawn.
    #[error("process spawn failed: {0}")]
    ProcessSpawn(String),

    /// Indicates process-group teardown could not be confirmed.
    #[error("teardown unconfirmed for {source_kind} pgid {pgid}: {reason}")]
    TeardownUnconfirmed {
        /// Diagnostic process-group identifier (never re-signalled).
        pgid: i32,
        /// Label identifying whether the group belonged to a child or build.
        source_kind: &'static str,
        /// Human-readable diagnostic explanation.
        reason: String,
    },

    /// Indicates a build operation failed or timed out.
    #[error("build error: {0}")]
    Build(String),

    /// Indicates an underlying I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Convenience result alias using [`RevolverError`].
pub type Result<T> = std::result::Result<T, RevolverError>;
