//! Working directory resolution, runtime directory policy enforcement, and
//! Windows `cmd.exe` working-directory compatibility checks.

use std::fs;
use std::path::{Component, Path, PathBuf};

use super::policy::DirectoryPolicy;
#[cfg(windows)]
use super::resolve::{
    is_ambiguous_windows_path_entry, is_ambiguous_windows_relative_path,
};
use crate::error::{Result, RevolverError};

/// Maximum UTF-16 code-unit length permitted for a standard Windows `cmd.exe`
/// working directory (`MAX_PATH` 260 minus 12-char 8.3 filename allowance).
const MAX_WINDOWS_CMD_CWD_UTF16_LEN: usize = 248;

/// Reserved DOS device names rejected as path components when translating a
/// canonical Windows `\\?\` path to a standard `cmd.exe` drive path.
const RESERVED_WINDOWS_DOS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5",
    "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5",
    "LPT6", "LPT7", "LPT8", "LPT9",
];

pub(super) fn resolve_working_directory(
    base_cwd: &Path,
    supplied: Option<&Path>,
    require_windows_cmd_safe: bool,
) -> Result<PathBuf> {
    if let Some(dir) = supplied {
        validate_raw_directory_input(dir, false)?;
    }
    let candidate = match supplied {
        Some(dir) => join_directory_base(base_cwd, dir),
        None => base_cwd.to_path_buf(),
    };
    let canonical = canonicalize_existing_directory(&candidate, false)?;
    derive_spawn_cwd(&canonical, require_windows_cmd_safe, false)
}

pub(super) fn build_directory_policy(
    allow_cd: bool,
    cd_constraints: &[PathBuf],
    startup_cwd: &Path,
) -> Result<DirectoryPolicy> {
    if allow_cd && !cd_constraints.is_empty() {
        return Err(RevolverError::InvalidConfig(
            "--allow-cd and --cd-constraint are mutually exclusive"
                .to_string(),
        ));
    }
    if !cd_constraints.is_empty() {
        let mut canonical_roots = Vec::with_capacity(cd_constraints.len());
        for raw_root in cd_constraints {
            validate_raw_directory_input(raw_root, false)?;
            let candidate = join_directory_base(startup_cwd, raw_root);
            let canonical =
                canonicalize_existing_directory(&candidate, false)?;
            canonical_roots.push(canonical);
        }
        return Ok(DirectoryPolicy::Constrained(canonical_roots));
    }
    if allow_cd {
        Ok(DirectoryPolicy::Unconstrained)
    } else {
        Ok(DirectoryPolicy::Disabled)
    }
}

pub(super) fn resolve_runtime_directory(
    policy: &DirectoryPolicy,
    startup_cwd: &Path,
    runtime_dir: Option<&str>,
    require_windows_cmd_safe: bool,
) -> Result<PathBuf> {
    let Some(raw) = runtime_dir else {
        return Ok(startup_cwd.to_path_buf());
    };
    if !policy.is_enabled() {
        return Err(RevolverError::PolicyViolation(
            "runtime 'directory' is disabled; configure --allow-cd or \
             --cd-constraint"
                .to_string(),
        ));
    }
    let raw_path = Path::new(raw);
    validate_raw_directory_input(raw_path, true)?;
    let candidate = join_directory_base(startup_cwd, raw_path);
    let canonical = canonicalize_existing_directory(&candidate, true)?;
    if let DirectoryPolicy::Constrained(roots) = policy
        && !roots.iter().any(|root| canonical.starts_with(root))
    {
        return Err(RevolverError::PolicyViolation(format!(
            "runtime directory '{}' (canonical '{}') is outside all allowed \
             --cd-constraint roots",
            raw,
            canonical.display()
        )));
    }
    derive_spawn_cwd(&canonical, require_windows_cmd_safe, true)
}

pub(super) fn apply_relative_components(base: &Path, raw: &Path) -> PathBuf {
    let mut result = base.to_path_buf();
    for component in raw.components() {
        match component {
            Component::CurDir => {},
            Component::ParentDir => {
                result.pop();
            },
            Component::Normal(part) => result.push(part),
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(component.as_os_str()),
        }
    }
    result
}

fn join_directory_base(base: &Path, raw: &Path) -> PathBuf {
    if raw.is_absolute() {
        return raw.to_path_buf();
    }
    #[cfg(windows)]
    if base.to_string_lossy().starts_with(r"\\?\") {
        // Win32 disables `/`, `.`, and `..` parsing on verbatim `\\?\` bases;
        // apply parsed components from the non-verbatim relative path directly.
        return apply_relative_components(base, raw);
    }
    base.join(raw)
}

fn validate_raw_directory_input(path: &Path, is_runtime: bool) -> Result<()> {
    let raw_os = path.as_os_str();
    let err = |reason: String| {
        if is_runtime {
            RevolverError::PolicyViolation(reason)
        } else {
            RevolverError::InvalidWorkingDirectory {
                path: path.to_path_buf(),
                reason,
            }
        }
    };
    if raw_os.is_empty() {
        return Err(err("directory path must not be empty".to_string()));
    }
    if path.to_string_lossy().contains('\0') {
        return Err(err(
            "directory path must not contain NUL bytes".to_string()
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if raw_os.encode_wide().any(|u| u == 0) {
            return Err(err(
                "directory path must not contain NUL code units".to_string()
            ));
        }
        if let Some(s) = path.to_str()
            && is_ambiguous_windows_relative_path(s)
        {
            return Err(err(
                "ambiguous Windows drive-relative or root-relative directory \
                 path; supply a strictly absolute path (for example \
                 C:\\dir) or a cwd-relative path"
                    .to_string(),
            ));
        }
        if is_ambiguous_windows_path_entry(path) {
            return Err(err(
                "ambiguous Windows drive-relative or root-relative directory \
                 path"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

fn canonicalize_existing_directory(
    candidate: &Path,
    is_runtime: bool,
) -> Result<PathBuf> {
    let wrap = |reason: String| {
        if is_runtime {
            RevolverError::PolicyViolation(format!(
                "invalid runtime directory '{}': {reason}",
                candidate.display()
            ))
        } else {
            RevolverError::InvalidWorkingDirectory {
                path: candidate.to_path_buf(),
                reason,
            }
        }
    };
    let metadata =
        fs::metadata(candidate).map_err(|err| wrap(err.to_string()))?;
    if !metadata.is_dir() {
        return Err(wrap("path is not a directory".to_string()));
    }
    fs::canonicalize(candidate).map_err(|err| wrap(err.to_string()))
}

fn derive_spawn_cwd(
    canonical: &Path,
    require_windows_cmd_safe: bool,
    is_runtime: bool,
) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        match windows_cmd_safe_cwd(canonical) {
            Ok(safe) => Ok(safe),
            Err(reason) if require_windows_cmd_safe => {
                if is_runtime {
                    Err(RevolverError::PolicyViolation(format!(
                        "runtime directory '{}' is not supported by Windows \
                         --build-with cmd.exe: {reason}",
                        canonical.display()
                    )))
                } else {
                    Err(RevolverError::InvalidWorkingDirectory {
                        path: canonical.to_path_buf(),
                        reason: format!(
                            "working directory is not supported by Windows \
                             --build-with cmd.exe: {reason}"
                        ),
                    })
                }
            },
            Err(_) => Ok(canonical.to_path_buf()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (require_windows_cmd_safe, is_runtime);
        Ok(canonical.to_path_buf())
    }
}

/// Validates and translates a canonical Windows verbatim path (`\\?\X:\...`)
/// into a standard `cmd.exe`-compatible local drive path (`X:\...`) over raw
/// UTF-16 code units.
///
/// Rejects UNC paths (`\\?\UNC\...`), non-verbatim inputs, paths of length
/// `>= 248` UTF-16 code units, forward slashes, empty/`.`/`..` segments,
/// segments ending in ASCII space or `.`, and reserved DOS device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, with or without
/// extension).
pub(crate) fn parse_windows_cmd_safe_utf16(
    canonical_units: &[u16],
) -> std::result::Result<Vec<u16>, String> {
    const PREFIX: [u16; 4] =
        [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if !canonical_units.starts_with(&PREFIX) {
        return Err(
            "canonical Windows path lacks '\\\\?\\' verbatim local drive prefix"
                .to_string(),
        );
    }
    let rest = &canonical_units[4..];
    if rest.len() < 3 {
        return Err(
            "canonical Windows path is not a local drive path".to_string()
        );
    }
    let drive = rest[0];
    let is_ascii_letter = (drive >= u16::from(b'A')
        && drive <= u16::from(b'Z'))
        || (drive >= u16::from(b'a') && drive <= u16::from(b'z'));
    if !is_ascii_letter
        || rest[1] != u16::from(b':')
        || rest[2] != u16::from(b'\\')
    {
        return Err(
            "UNC and non-drive Windows paths are unsupported as cmd.exe \
             working directories"
                .to_string(),
        );
    }
    if rest.len() >= MAX_WINDOWS_CMD_CWD_UTF16_LEN {
        return Err(format!(
            "directory path length ({} UTF-16 code units) reaches or exceeds \
             the Windows cmd.exe limit ({MAX_WINDOWS_CMD_CWD_UTF16_LEN})",
            rest.len()
        ));
    }
    let tail = &rest[3..];
    if !tail.is_empty() {
        if tail.contains(&u16::from(b'/')) {
            return Err(
                "directory path contains '/' which standard Windows path \
                 parsing treats as a separator"
                    .to_string(),
            );
        }
        for segment in tail.split(|&u| u == u16::from(b'\\')) {
            if segment.is_empty() {
                return Err(
                    "directory path contains an empty or trailing separator \
                     segment"
                        .to_string(),
                );
            }
            if segment == [u16::from(b'.')]
                || segment == [u16::from(b'.'), u16::from(b'.')]
            {
                return Err(
                    "directory path contains unnormalized '.' or '..' segment"
                        .to_string(),
                );
            }
            if let Some(&last) = segment.last()
                && (last == u16::from(b' ') || last == u16::from(b'.'))
            {
                return Err(
                    "directory path contains a segment ending in space or '.' \
                     which standard Windows path parsing alters"
                        .to_string(),
                );
            }
            if is_reserved_windows_dos_segment(segment) {
                return Err(
                    "directory path contains a reserved Windows DOS device \
                     name segment"
                        .to_string(),
                );
            }
        }
    }
    Ok(rest.to_vec())
}

fn is_reserved_windows_dos_segment(segment: &[u16]) -> bool {
    let stem_end = segment
        .iter()
        .position(|&u| u == u16::from(b'.'))
        .unwrap_or(segment.len());
    let mut stem = &segment[..stem_end];
    while stem.last() == Some(&u16::from(b' ')) {
        stem = &stem[..stem.len() - 1];
    }
    if stem.is_empty() || stem.len() > 4 {
        return false;
    }
    let mut ascii = [0u8; 4];
    for (idx, &unit) in stem.iter().enumerate() {
        if unit > 0x7F {
            return false;
        }
        ascii[idx] = (unit as u8).to_ascii_uppercase();
    }
    let Ok(stem_str) = std::str::from_utf8(&ascii[..stem.len()]) else {
        return false;
    };
    RESERVED_WINDOWS_DOS_NAMES.contains(&stem_str)
}

/// Portable `&str` validator mirroring Windows `cmd.exe` verbatim-to-drive
/// translation rules for cross-platform unit testing.
///
/// # Errors
///
/// Returns an explanatory error message when `canonical` cannot safely
/// translate to a standard `cmd.exe`-compatible local drive path.
pub fn validate_windows_cmd_safe_canonical_path(
    canonical: &str,
) -> std::result::Result<String, String> {
    let units: Vec<u16> = canonical.encode_utf16().collect();
    let stripped = parse_windows_cmd_safe_utf16(&units)?;
    String::from_utf16(&stripped)
        .map_err(|_| "stripped path is not valid UTF-16".to_string())
}

#[cfg(windows)]
fn windows_cmd_safe_cwd(
    canonical: &Path,
) -> std::result::Result<PathBuf, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let units: Vec<u16> = canonical.as_os_str().encode_wide().collect();
    let stripped_units = parse_windows_cmd_safe_utf16(&units)?;
    let stripped = PathBuf::from(OsString::from_wide(&stripped_units));
    let roundtrip = fs::canonicalize(&stripped).map_err(|err| {
        format!(
            "canonical round-trip verification failed for '{}': {err}",
            stripped.display()
        )
    })?;
    if roundtrip != canonical {
        return Err(format!(
            "de-verbatimized path '{}' resolved to '{}' instead of '{}'",
            stripped.display(),
            roundtrip.display(),
            canonical.display()
        ));
    }
    Ok(stripped)
}
