//! Startup primary executable pinning and explicit relative command
//! resolution.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use super::directory::apply_relative_components;
use crate::error::{Result, RevolverError};

/// Maximum `e_lfanew` offset accepted by the diagnostic PE header preflight
/// (16 MiB).
const MAX_PE_HEADER_OFFSET: u64 = 16 * 1024 * 1024;

/// Disallowed Windows script and shortcut extensions rejected as primary
/// `<command>` executables.
const DISALLOWED_WINDOWS_EXTENSIONS: &[&str] =
    &["bat", "cmd", "pif", "ps1", "vbs", "js"];

pub(super) struct ResolvedPrimaryCommand {
    /// Startup-resolved absolute executable path.
    pub(super) resolved_command: PathBuf,
    /// Preserved operator-supplied explicit relative subpath (containing a
    /// path separator) when `<command>` is neither absolute nor a bare `PATH`
    /// name.
    pub(super) relative_command: Option<PathBuf>,
}

pub(super) fn resolve_primary_executable(
    command: &str,
    cwd: &Path,
    startup_path: Option<&OsStr>,
) -> Result<ResolvedPrimaryCommand> {
    if command.is_empty() || command.contains('\0') {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: "command must be non-empty and contain no NUL bytes"
                .to_string(),
        });
    }
    let raw_path = Path::new(command);
    #[cfg(windows)]
    if is_ambiguous_windows_relative_path(command) {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: "ambiguous Windows drive-relative or root-relative \
                     executable path; supply a strictly absolute path \
                     (for example C:\\dir\\app.exe) or a cwd-relative path"
                .to_string(),
        });
    }
    let has_separator = command.contains('/')
        || (cfg!(windows)
            && (command.contains('\\') || has_windows_drive_prefix(command)));
    let (candidate, relative_command) = if has_separator {
        if raw_path.is_absolute() {
            (normalize_absolute_path(raw_path), None)
        } else {
            (
                apply_relative_components(
                    &normalize_absolute_path(cwd),
                    raw_path,
                ),
                Some(raw_path.to_path_buf()),
            )
        }
    } else {
        (search_in_startup_path(command, cwd, startup_path)?, None)
    };
    if !candidate.is_absolute() {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "resolved executable '{}' is not strictly absolute",
                candidate.display()
            ),
        });
    }
    verify_executable_file(command, &candidate)?;
    Ok(ResolvedPrimaryCommand {
        resolved_command: candidate,
        relative_command,
    })
}

pub(super) fn resolve_and_preflight_relative_command(
    raw_command: &str,
    startup_resolved: &Path,
    relative_command: Option<&Path>,
    effective_cwd: &Path,
    directory_overridden: bool,
) -> Result<PathBuf> {
    let Some(rel) = relative_command else {
        return Ok(startup_resolved.to_path_buf());
    };
    let candidate = if directory_overridden {
        apply_relative_components(&normalize_absolute_path(effective_cwd), rel)
    } else {
        startup_resolved.to_path_buf()
    };
    if !candidate.is_absolute() {
        return Err(RevolverError::InvalidExecutable {
            command: raw_command.to_string(),
            reason: format!(
                "resolved executable '{}' is not strictly absolute",
                candidate.display()
            ),
        });
    }
    verify_executable_file(raw_command, &candidate)?;
    Ok(candidate)
}

fn has_windows_drive_prefix(command: &str) -> bool {
    let bytes = command.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Reports whether `raw` is an ambiguous Windows drive-relative (`C:app.exe`)
/// or drive-less root-relative (`\dir\app.exe`, `/dir/app.exe`) path that
/// depends on per-drive or current-drive ambient state rather than being
/// strictly absolute or strictly cwd-relative.
#[must_use]
pub fn is_ambiguous_windows_relative_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if has_windows_drive_prefix(raw) {
        return !matches!(bytes.get(2), Some(b'\\' | b'/'));
    }
    if matches!(bytes.first(), Some(b'\\' | b'/')) {
        // UNC / verbatim / device paths begin with two separators (\\ or //).
        return !matches!(bytes.get(1), Some(b'\\' | b'/'));
    }
    false
}

/// Reports whether `raw` represents a strictly absolute Windows path
/// (drive-anchored `C:\...` / `C:/...` or UNC/verbatim `\\server\share...`).
#[must_use]
pub fn is_strictly_absolute_windows_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if has_windows_drive_prefix(raw) {
        return matches!(bytes.get(2), Some(b'\\' | b'/'));
    }
    if bytes.len() > 2
        && matches!(bytes[0], b'\\' | b'/')
        && matches!(bytes[1], b'\\' | b'/')
    {
        return true;
    }
    false
}

#[cfg(windows)]
pub(super) fn is_ambiguous_windows_path_entry(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    let mut has_prefix = false;
    let mut has_root = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) => has_prefix = true,
            Component::RootDir => has_root = true,
            _ => {},
        }
    }
    has_prefix != has_root
}

/// Validates and normalizes a bare Windows `<command>` name into the single
/// `.exe` filename to probe in startup `PATH`.
///
/// Rejects script and shortcut extensions (`.bat`, `.cmd`, `.pif`, `.ps1`,
/// `.vbs`, `.js`) and any non-`.exe` extension rather than consulting
/// `PATHEXT`.
///
/// # Errors
///
/// Returns [`RevolverError::InvalidExecutable`] when `command` has a
/// disallowed script or shortcut extension.
pub fn resolve_windows_bare_candidate_name(command: &str) -> Result<String> {
    if let Some(ext) = Path::new(command).extension().and_then(OsStr::to_str) {
        if ext.eq_ignore_ascii_case("exe") {
            return Ok(command.to_string());
        }
        if DISALLOWED_WINDOWS_EXTENSIONS
            .iter()
            .any(|bad| ext.eq_ignore_ascii_case(bad))
        {
            return Err(RevolverError::InvalidExecutable {
                command: command.to_string(),
                reason: format!(
                    "Windows primary executables must be native PE '.exe' \
                     binaries; '.{ext}' scripts/shortcuts are not supported \
                     (invoke via an interpreter .exe instead)"
                ),
            });
        }
    }
    Ok(format!("{command}.exe"))
}

fn search_in_startup_path(
    command: &str,
    cwd: &Path,
    startup_path: Option<&OsStr>,
) -> Result<PathBuf> {
    #[cfg(windows)]
    let probe_name = resolve_windows_bare_candidate_name(command)?;
    #[cfg(not(windows))]
    let probe_name = command.to_string();

    let Some(path_var) = startup_path else {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: "bare command cannot be resolved without startup PATH"
                .to_string(),
        });
    };
    for dir in env::split_paths(path_var) {
        #[cfg(windows)]
        if is_ambiguous_windows_path_entry(&dir) {
            continue;
        }
        let base = if dir.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if dir.is_absolute() {
            dir
        } else {
            cwd.join(dir)
        };
        let candidate = normalize_absolute_path(&base.join(&probe_name));
        if candidate.is_absolute() && is_executable_regular_file(&candidate) {
            return Ok(candidate);
        }
    }
    Err(RevolverError::InvalidExecutable {
        command: command.to_string(),
        reason: "executable not found in operator startup PATH".to_string(),
    })
}

fn normalize_absolute_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {},
            Component::ParentDir => {
                normalized.pop();
            },
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn is_executable_regular_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

fn verify_executable_file(command: &str, path: &Path) -> Result<()> {
    let metadata = fs::metadata(path).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("cannot stat '{}': {err}", path.display()),
        }
    })?;
    if !metadata.is_file() {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("'{}' is not a regular file", path.display()),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(RevolverError::InvalidExecutable {
                command: command.to_string(),
                reason: format!("'{}' is not executable", path.display()),
            });
        }
        verify_unix_executable_header(command, path)?;
    }
    #[cfg(windows)]
    {
        verify_windows_pe_file(command, path)?;
    }
    Ok(())
}

/// Runs the bounded diagnostic Windows native PE `.exe` verification on
/// `path`.
///
/// Confirms that `path` is a regular file ending in `.exe` (ASCII
/// case-insensitively), begins with the `MZ` DOS magic, and contains a valid
/// `PE\0\0` signature at the bounded `e_lfanew` offset. This is a diagnostic
/// fail-fast check (not a TOCTOU-free byte-identity proof); launch-time
/// enforcement additionally relies on explicit `lpApplicationName` passed to
/// `CreateProcessW`.
///
/// # Errors
///
/// Returns [`RevolverError::InvalidExecutable`] when `path` is not a regular
/// `.exe` file with a valid PE header.
pub fn verify_windows_pe_file(command: &str, path: &Path) -> Result<()> {
    let ext = path.extension().and_then(OsStr::to_str);
    if !ext.is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "'{}' is not a native '.exe' executable (script/shortcut \
                 wrappers such as .bat, .cmd, .pif, .ps1, .vbs, and .js are \
                 rejected)",
                path.display()
            ),
        });
    }
    let metadata = fs::metadata(path).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("cannot stat '{}': {err}", path.display()),
        }
    })?;
    if !metadata.is_file() {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("'{}' is not a regular file", path.display()),
        });
    }
    let file_len = metadata.len();
    if file_len < 64 {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "'{}' is too small to be a valid Windows PE executable",
                path.display()
            ),
        });
    }
    let mut file =
        File::open(path).map_err(|err| RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("cannot open '{}': {err}", path.display()),
        })?;
    let mut dos_header = [0u8; 64];
    file.read_exact(&mut dos_header).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "cannot read DOS header of '{}': {err}",
                path.display()
            ),
        }
    })?;
    if dos_header[0..2] != *b"MZ" {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "'{}' lacks Windows PE 'MZ' magic header",
                path.display()
            ),
        });
    }
    let e_lfanew = u64::from(u32::from_le_bytes([
        dos_header[60],
        dos_header[61],
        dos_header[62],
        dos_header[63],
    ]));
    if !(64..=MAX_PE_HEADER_OFFSET).contains(&e_lfanew)
        || e_lfanew.saturating_add(4) > file_len
    {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "'{}' has invalid PE header offset ({e_lfanew})",
                path.display()
            ),
        });
    }
    file.seek(SeekFrom::Start(e_lfanew)).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "cannot seek to PE header in '{}': {err}",
                path.display()
            ),
        }
    })?;
    let mut pe_sig = [0u8; 4];
    file.read_exact(&mut pe_sig).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "cannot read PE signature of '{}': {err}",
                path.display()
            ),
        }
    })?;
    if pe_sig != *b"PE\0\0" {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "'{}' lacks valid Windows 'PE\\0\\0' signature",
                path.display()
            ),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn verify_unix_executable_header(command: &str, path: &Path) -> Result<()> {
    let mut file =
        File::open(path).map_err(|err| RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!("cannot open '{}': {err}", path.display()),
        })?;
    let mut header = [0u8; 4];
    let read_len = file.read(&mut header).map_err(|err| {
        RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: format!(
                "cannot read header of '{}': {err}",
                path.display()
            ),
        }
    })?;
    if read_len >= 2 && header[0] == b'#' && header[1] == b'!' {
        return Ok(());
    }
    if read_len == 4 && is_native_unix_magic(header) {
        return Ok(());
    }
    Err(RevolverError::InvalidExecutable {
        command: command.to_string(),
        reason: format!(
            "'{}' lacks native executable magic or explicit '#!' shebang",
            path.display()
        ),
    })
}

#[cfg(unix)]
const fn is_native_unix_magic(header: [u8; 4]) -> bool {
    #[cfg(target_os = "linux")]
    {
        matches!(header, [0x7F, b'E', b'L', b'F'])
    }
    #[cfg(target_os = "macos")]
    {
        matches!(
            header,
            [0xFE, 0xED, 0xFA, 0xCE]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCF, 0xFA, 0xED, 0xFE]
                | [0xCA, 0xFE, 0xBA, 0xBE]
                | [0xBE, 0xBA, 0xFE, 0xCA]
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        matches!(header, [0x7F, b'E', b'L', b'F'])
    }
}
