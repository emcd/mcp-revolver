//! Runtime argument and environment override policies and validators.

use std::collections::BTreeMap;
use std::path::PathBuf;

use regex::{Regex, RegexBuilder};

use super::windows_env::{
    compare_utf16_ordinal_ignore_case, eq_str_windows_env,
    eq_utf16_ordinal_ignore_case, remove_utf16_env_entry, str_to_utf16,
    upsert_utf16_env_entry,
};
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

/// Policy governing runtime `directory` overrides on `restart_server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryPolicy {
    /// Rejects runtime `directory` overrides.
    Disabled,
    /// Accepts any valid existing directory.
    Unconstrained,
    /// Restricts runtime `directory` to existing directories whose canonical
    /// path satisfies `Path::starts_with` against at least one canonicalized
    /// constraint root (disjunction).
    Constrained(Vec<PathBuf>),
}

impl DirectoryPolicy {
    /// Reports whether runtime `directory` overrides are enabled.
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
    parse_startup_environment_with_mode(
        raw_inherits,
        raw_assigns,
        cfg!(windows),
    )
}

pub(crate) fn parse_startup_environment_with_mode(
    raw_inherits: &[String],
    raw_assigns: &[String],
    windows_case_insensitive: bool,
) -> Result<(Vec<String>, BTreeMap<String, String>)> {
    let mut seen_inherits: Vec<String> =
        Vec::with_capacity(raw_inherits.len());
    let mut inherits = Vec::with_capacity(raw_inherits.len());
    for name in raw_inherits {
        if !is_valid_env_name(name) {
            return Err(RevolverError::InvalidConfig(format!(
                "invalid --inherit-envvar name: '{name}'"
            )));
        }
        if seen_inherits.iter().any(|existing| {
            env_names_equal(existing, name, windows_case_insensitive)
        }) {
            return Err(RevolverError::InvalidConfig(format!(
                "duplicate --inherit-envvar name: '{name}'"
            )));
        }
        seen_inherits.push(name.clone());
        inherits.push(name.clone());
    }
    let mut seen_assigns: Vec<String> = Vec::with_capacity(raw_assigns.len());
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
        if seen_inherits.iter().any(|existing| {
            env_names_equal(existing, name, windows_case_insensitive)
        }) {
            return Err(RevolverError::InvalidConfig(format!(
                "--inherit-envvar and --assign-envvar collide on '{name}'"
            )));
        }
        if seen_assigns.iter().any(|existing| {
            env_names_equal(existing, name, windows_case_insensitive)
        }) {
            return Err(RevolverError::InvalidConfig(format!(
                "duplicate --assign-envvar name: '{name}'"
            )));
        }
        seen_assigns.push(name.to_string());
        assigns.insert(name.to_string(), value.to_string());
    }
    Ok((inherits, assigns))
}

fn env_names_equal(
    lhs: &str,
    rhs: &str,
    windows_case_insensitive: bool,
) -> bool {
    if windows_case_insensitive {
        eq_str_windows_env(lhs, rhs)
    } else {
        lhs == rhs
    }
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
    resolve_environment_with_mode(
        clear_environment,
        inherit_envvars,
        assign_envvars,
        policy,
        ambient,
        runtime_env,
        cfg!(windows),
    )
}

pub(crate) fn resolve_environment_with_mode(
    clear_environment: bool,
    inherit_envvars: &[String],
    assign_envvars: &BTreeMap<String, String>,
    policy: &EnvironmentPolicy,
    ambient: &BTreeMap<String, String>,
    runtime_env: Option<&BTreeMap<String, Option<String>>>,
    windows_case_insensitive: bool,
) -> Result<BTreeMap<String, String>> {
    let mut resolved = if clear_environment {
        let mut filtered = BTreeMap::new();
        for name in inherit_envvars {
            if windows_case_insensitive {
                if let Some((orig_k, value)) =
                    ambient.iter().find(|(k, _)| eq_str_windows_env(k, name))
                {
                    upsert_btree_env(
                        &mut filtered,
                        orig_k.clone(),
                        value.clone(),
                        true,
                    );
                }
            } else if let Some(value) = ambient.get(name) {
                filtered.insert(name.clone(), value.clone());
            }
        }
        filtered
    } else if windows_case_insensitive {
        let mut deduped = BTreeMap::new();
        for (k, v) in ambient {
            upsert_btree_env(&mut deduped, k.clone(), v.clone(), true);
        }
        deduped
    } else {
        ambient.clone()
    };
    for (name, value) in assign_envvars {
        upsert_btree_env(
            &mut resolved,
            name.clone(),
            value.clone(),
            windows_case_insensitive,
        );
    }
    let Some(overrides) = runtime_env else {
        return Ok(resolved);
    };
    let entries: Vec<(String, Option<String>)> = overrides
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    validate_runtime_env_entries(&entries, policy, windows_case_insensitive)?;
    for (name, value_opt) in &entries {
        match value_opt {
            Some(value) => {
                upsert_btree_env(
                    &mut resolved,
                    name.clone(),
                    value.clone(),
                    windows_case_insensitive,
                );
            },
            None => {
                remove_btree_env(
                    &mut resolved,
                    name,
                    windows_case_insensitive,
                );
            },
        }
    }
    Ok(resolved)
}

/// Resolves a Windows child environment directly over native ordered UTF-16
/// `(name, value)` entries without UTF-8 conversion.
///
/// Preserves ambient Unicode variable names, unpaired UTF-16 surrogates, and
/// `=X:` drive-cwd pseudo-variables while applying `--clear-environment`,
/// `--inherit-envvar`, `--assign-envvar`, and authorized runtime `environment`
/// overrides/deletions under Windows UTF-16 ordinal case-insensitive
/// equivalence (`CompareStringOrdinal(..., bIgnoreCase = TRUE)`).
///
/// # Errors
///
/// Returns [`RevolverError::PolicyViolation`] if runtime environment overrides
/// are disabled, contain invalid variable names or values, contain equivalent
/// conflicting keys (set/set, set/null, or null/null), or fail
/// `--envvar-regex`.
pub(super) fn resolve_windows_environment_utf16(
    clear_environment: bool,
    inherit_envvars: &[String],
    assign_envvars: &BTreeMap<String, String>,
    policy: &EnvironmentPolicy,
    native_ambient: &[(Vec<u16>, Vec<u16>)],
    runtime_env: Option<&[(String, Option<String>)]>,
) -> Result<Vec<(Vec<u16>, Vec<u16>)>> {
    if let Some(entries) = runtime_env {
        validate_runtime_env_entries(entries, policy, true)?;
    }

    let mut resolved: Vec<(Vec<u16>, Vec<u16>)> = if clear_environment {
        let mut filtered = Vec::new();
        for name in inherit_envvars {
            let target = str_to_utf16(name);
            if let Some((orig_k, orig_v)) = native_ambient
                .iter()
                .rev()
                .find(|(k, _)| eq_utf16_ordinal_ignore_case(k, &target))
            {
                upsert_utf16_env_entry(
                    &mut filtered,
                    orig_k.clone(),
                    orig_v.clone(),
                );
            }
        }
        filtered
    } else {
        let mut deduped = Vec::with_capacity(native_ambient.len());
        for (k, v) in native_ambient {
            upsert_utf16_env_entry(&mut deduped, k.clone(), v.clone());
        }
        deduped
    };

    for (name, value) in assign_envvars {
        upsert_utf16_env_entry(
            &mut resolved,
            str_to_utf16(name),
            str_to_utf16(value),
        );
    }

    if let Some(entries) = runtime_env {
        for (name, value_opt) in entries {
            let key_u16 = str_to_utf16(name);
            match value_opt {
                Some(value) => {
                    upsert_utf16_env_entry(
                        &mut resolved,
                        key_u16,
                        str_to_utf16(value),
                    );
                },
                None => {
                    remove_utf16_env_entry(&mut resolved, &key_u16);
                },
            }
        }
    }

    resolved.sort_by(|(a, _), (b, _)| compare_utf16_ordinal_ignore_case(a, b));
    Ok(resolved)
}

fn upsert_btree_env(
    map: &mut BTreeMap<String, String>,
    name: String,
    value: String,
    windows_case_insensitive: bool,
) {
    if windows_case_insensitive {
        let matching: Vec<String> = map
            .keys()
            .filter(|k| eq_str_windows_env(k, &name))
            .cloned()
            .collect();
        for old in matching {
            map.remove(&old);
        }
    }
    map.insert(name, value);
}

fn remove_btree_env(
    map: &mut BTreeMap<String, String>,
    name: &str,
    windows_case_insensitive: bool,
) {
    if windows_case_insensitive {
        let matching: Vec<String> = map
            .keys()
            .filter(|k| eq_str_windows_env(k, name))
            .cloned()
            .collect();
        for old in matching {
            map.remove(&old);
        }
    } else {
        map.remove(name);
    }
}

fn validate_runtime_env_entries(
    entries: &[(String, Option<String>)],
    policy: &EnvironmentPolicy,
    windows_case_insensitive: bool,
) -> Result<()> {
    let regex_guard = match policy {
        EnvironmentPolicy::Disabled => {
            return Err(RevolverError::PolicyViolation(
                "runtime 'environment' overrides are disabled; configure \
                 --envvar-regex or --allow-envvar-assignment"
                    .to_string(),
            ));
        },
        EnvironmentPolicy::AllowUnconstrained => None,
        EnvironmentPolicy::Regex { pattern, compiled } => {
            Some((pattern.as_str(), compiled))
        },
    };
    let mut seen: Vec<&str> = Vec::with_capacity(entries.len());
    for (name, value_opt) in entries {
        if !is_valid_env_name(name) {
            return Err(RevolverError::PolicyViolation(format!(
                "invalid environment variable name: '{name}'"
            )));
        }
        if let Some(prev) = seen
            .iter()
            .copied()
            .find(|prev| env_names_equal(prev, name, windows_case_insensitive))
        {
            return Err(RevolverError::PolicyViolation(format!(
                "conflicting equivalent runtime environment keys '{prev}' and \
                 '{name}'"
            )));
        }
        seen.push(name.as_str());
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
    Ok(())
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
