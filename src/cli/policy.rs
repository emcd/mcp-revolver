//! Runtime argument and environment override policies and validators.

use std::collections::{BTreeMap, BTreeSet};

use regex::{Regex, RegexBuilder};

use crate::error::{Result, RevolverError};

/// Policy governing runtime `arguments` overrides on `restart_server`.
#[derive(Debug, Clone)]
pub enum ArgumentsPolicy {
    /// Rejects runtime `arguments` overrides.
    Disabled,
    /// Accepts arbitrary runtime `arguments` (excluding NUL bytes).
    AllowUnconstrained,
    /// Validates runtime `arguments` via injective token pre-check and regex.
    Regex {
        /// Original operator pattern string.
        pattern: String,
        /// Full-match compiled regular expression.
        compiled: Regex,
    },
}

impl ArgumentsPolicy {
    /// Reports whether runtime `arguments` overrides are enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Policy governing runtime `environment` overrides and deletions on
/// `restart_server`.
#[derive(Debug, Clone)]
pub enum EnvironmentPolicy {
    /// Rejects runtime `environment` overrides.
    Disabled,
    /// Accepts arbitrary valid POSIX env var names and clean values.
    AllowUnconstrained,
    /// Validates runtime `environment` variable names against a full-match
    /// regex.
    Regex {
        /// Original operator pattern string.
        pattern: String,
        /// Full-match compiled regular expression.
        compiled: Regex,
    },
}

impl EnvironmentPolicy {
    /// Reports whether runtime `environment` overrides are enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Validates that a string conforms to the POSIX environment variable name
/// grammar (`[A-Za-z_][A-Za-z0-9_]*`).
#[must_use]
pub fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Validates that an environment variable value contains no NUL or ASCII
/// control bytes (except horizontal tab `0x09`).
#[must_use]
pub fn is_valid_env_value(value: &str) -> bool {
    value.bytes().all(|byte| {
        byte == b'\t' || (!byte.is_ascii_control() && byte != 0x00)
    })
}

/// Compiles a full-match regex (`\A(?:<pattern>)\z`) with `multi_line(false)`
/// and `dot_matches_new_line(false)`.
///
/// # Errors
///
/// Returns [`RevolverError::InvalidRegex`] if `<pattern>` fails to compile.
pub fn compile_full_match_regex(
    flag: &'static str,
    pattern: &str,
) -> Result<Regex> {
    let anchored = format!(r"\A(?:{pattern})\z");
    RegexBuilder::new(&anchored)
        .multi_line(false)
        .dot_matches_new_line(false)
        .build()
        .map_err(|source| RevolverError::InvalidRegex { flag, source })
}

pub(super) fn build_arguments_policy(
    allow_arguments: bool,
    arguments_regex: Option<String>,
) -> Result<ArgumentsPolicy> {
    if allow_arguments && arguments_regex.is_some() {
        return Err(RevolverError::InvalidConfig(
            "--allow-arguments and --arguments-regex are mutually exclusive"
                .to_string(),
        ));
    }
    if let Some(pattern) = arguments_regex {
        let compiled =
            compile_full_match_regex("--arguments-regex", &pattern)?;
        return Ok(ArgumentsPolicy::Regex { pattern, compiled });
    }
    if allow_arguments {
        Ok(ArgumentsPolicy::AllowUnconstrained)
    } else {
        Ok(ArgumentsPolicy::Disabled)
    }
}

pub(super) fn build_environment_policy(
    allow_assignment: bool,
    envvar_regex: Option<String>,
) -> Result<EnvironmentPolicy> {
    if allow_assignment && envvar_regex.is_some() {
        return Err(RevolverError::InvalidConfig(
            "--allow-envvar-assignment and --envvar-regex are mutually \
             exclusive"
                .to_string(),
        ));
    }
    if let Some(pattern) = envvar_regex {
        let compiled = compile_full_match_regex("--envvar-regex", &pattern)?;
        return Ok(EnvironmentPolicy::Regex { pattern, compiled });
    }
    if allow_assignment {
        Ok(EnvironmentPolicy::AllowUnconstrained)
    } else {
        Ok(EnvironmentPolicy::Disabled)
    }
}

pub(super) fn parse_startup_environment(
    raw_inherits: &[String],
    raw_assigns: &[String],
) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    let mut seen_inherits = BTreeSet::new();
    let mut inherits = Vec::with_capacity(raw_inherits.len());
    for name in raw_inherits {
        if !is_valid_env_name(name) {
            return Err(RevolverError::InvalidConfig(format!(
                "invalid --inherit-envvar name: '{name}'"
            )));
        }
        if !seen_inherits.insert(name.clone()) {
            return Err(RevolverError::InvalidConfig(format!(
                "duplicate --inherit-envvar name: '{name}'"
            )));
        }
        inherits.push(name.clone());
    }
    let mut assigns = BTreeMap::new();
    for entry in raw_assigns {
        let Some((name, value)) = entry.split_once('=') else {
            return Err(RevolverError::InvalidConfig(format!(
                "--assign-envvar must use NAME=VALUE syntax: '{entry}'"
            )));
        };
        if !is_valid_env_name(name) {
            return Err(RevolverError::InvalidConfig(format!(
                "invalid --assign-envvar name: '{name}'"
            )));
        }
        if !is_valid_env_value(value) {
            return Err(RevolverError::InvalidConfig(format!(
                "invalid control character in --assign-envvar value for \
                 '{name}'"
            )));
        }
        if seen_inherits.contains(name) {
            return Err(RevolverError::InvalidConfig(format!(
                "--inherit-envvar and --assign-envvar collide on '{name}'"
            )));
        }
        assigns.insert(name.to_string(), value.to_string());
    }
    Ok((inherits, assigns))
}

pub(super) fn resolve_arguments(
    policy: &ArgumentsPolicy,
    default_args: &[String],
    runtime_args: Option<&[String]>,
) -> Result<Vec<String>> {
    let Some(args) = runtime_args else {
        return Ok(default_args.to_vec());
    };
    match policy {
        ArgumentsPolicy::Disabled => Err(RevolverError::PolicyViolation(
            "runtime 'arguments' are disabled; configure --arguments-regex or \
             --allow-arguments"
                .to_string(),
        )),
        ArgumentsPolicy::AllowUnconstrained => {
            for arg in args {
                if arg.contains('\0') {
                    return Err(RevolverError::PolicyViolation(
                        "runtime arguments must not contain NUL bytes"
                            .to_string(),
                    ));
                }
            }
            Ok(args.to_vec())
        },
        ArgumentsPolicy::Regex { pattern, compiled } => {
            validate_injective_tokens(args)?;
            let joined = args.join(" ");
            if !compiled.is_match(&joined) {
                return Err(RevolverError::PolicyViolation(format!(
                    "runtime arguments '{joined}' do not match \
                     --arguments-regex '{pattern}'"
                )));
            }
            Ok(args.to_vec())
        },
    }
}

pub(super) fn resolve_environment(
    clear_environment: bool,
    inherit_envvars: &[String],
    assign_envvars: &BTreeMap<String, String>,
    policy: &EnvironmentPolicy,
    ambient: &BTreeMap<String, String>,
    runtime_env: Option<&BTreeMap<String, Option<String>>>,
) -> Result<BTreeMap<String, String>> {
    let mut resolved = if clear_environment {
        let mut filtered = BTreeMap::new();
        for name in inherit_envvars {
            if let Some(value) = ambient.get(name) {
                filtered.insert(name.clone(), value.clone());
            }
        }
        filtered
    } else {
        ambient.clone()
    };
    for (name, value) in assign_envvars {
        resolved.insert(name.clone(), value.clone());
    }
    let Some(overrides) = runtime_env else {
        return Ok(resolved);
    };
    match policy {
        EnvironmentPolicy::Disabled => {
            return Err(RevolverError::PolicyViolation(
                "runtime 'environment' overrides are disabled; configure \
                 --envvar-regex or --allow-envvar-assignment"
                    .to_string(),
            ));
        },
        EnvironmentPolicy::AllowUnconstrained => {
            apply_runtime_env_overrides(&mut resolved, overrides, None)?;
        },
        EnvironmentPolicy::Regex { pattern, compiled } => {
            apply_runtime_env_overrides(
                &mut resolved,
                overrides,
                Some((pattern.as_str(), compiled)),
            )?;
        },
    }
    Ok(resolved)
}

fn validate_injective_tokens(args: &[String]) -> Result<()> {
    for (index, token) in args.iter().enumerate() {
        if token.is_empty() {
            return Err(RevolverError::PolicyViolation(format!(
                "runtime argument at index {index} must not be empty under \
                 --arguments-regex"
            )));
        }
        for byte in token.bytes() {
            if byte.is_ascii_control() || byte == 0x7F {
                return Err(RevolverError::PolicyViolation(format!(
                    "runtime argument at index {index} contains disallowed \
                     control byte 0x{byte:02x}"
                )));
            }
            if byte.is_ascii_whitespace() {
                return Err(RevolverError::PolicyViolation(format!(
                    "runtime argument at index {index} contains disallowed \
                     whitespace byte 0x{byte:02x} under --arguments-regex"
                )));
            }
        }
    }
    Ok(())
}

fn apply_runtime_env_overrides(
    resolved: &mut BTreeMap<String, String>,
    overrides: &BTreeMap<String, Option<String>>,
    regex_guard: Option<(&str, &Regex)>,
) -> Result<()> {
    for (name, value_opt) in overrides {
        if !is_valid_env_name(name) {
            return Err(RevolverError::PolicyViolation(format!(
                "invalid environment variable name: '{name}'"
            )));
        }
        if let Some((pattern, compiled)) = regex_guard
            && !compiled.is_match(name)
        {
            return Err(RevolverError::PolicyViolation(format!(
                "environment variable '{name}' does not match \
                 --envvar-regex '{pattern}'"
            )));
        }
        if let Some(value) = value_opt
            && !is_valid_env_value(value)
        {
            return Err(RevolverError::PolicyViolation(format!(
                "environment variable '{name}' value contains disallowed \
                 control characters"
            )));
        }
    }
    for (name, value_opt) in overrides {
        match value_opt {
            Some(value) => {
                resolved.insert(name.clone(), value.clone());
            },
            None => {
                resolved.remove(name);
            },
        }
    }
    Ok(())
}
