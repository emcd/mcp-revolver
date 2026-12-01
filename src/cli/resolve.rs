//! Working directory resolution and startup primary executable pinning.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::error::{Result, RevolverError};

pub(super) fn resolve_working_directory(
    base_cwd: &Path,
    supplied: Option<&Path>,
) -> Result<PathBuf> {
    let candidate = match supplied {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => base_cwd.join(dir),
        None => base_cwd.to_path_buf(),
    };
    let metadata = fs::metadata(&candidate).map_err(|err| {
        RevolverError::InvalidWorkingDirectory {
            path: candidate.clone(),
            reason: err.to_string(),
        }
    })?;
    if !metadata.is_dir() {
        return Err(RevolverError::InvalidWorkingDirectory {
            path: candidate,
            reason: "path is not a directory".to_string(),
        });
    }
    fs::canonicalize(&candidate).map_err(|err| {
        RevolverError::InvalidWorkingDirectory {
            path: candidate,
            reason: err.to_string(),
        }
    })
}

pub(super) fn resolve_primary_executable(
    command: &str,
    cwd: &Path,
    startup_path: Option<&str>,
) -> Result<PathBuf> {
    if command.is_empty() || command.contains('\0') {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: "command must be non-empty and contain no NUL bytes"
                .to_string(),
        });
    }
    let raw_path = Path::new(command);
    let has_separator =
        command.contains('/') || (cfg!(windows) && command.contains('\\'));
    let candidate = if has_separator {
        let joined = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            cwd.join(raw_path)
        };
        normalize_absolute_path(&joined)
    } else {
        search_in_startup_path(command, cwd, startup_path)?
    };
    verify_executable_file(command, &candidate)?;
    Ok(candidate)
}

fn search_in_startup_path(
    command: &str,
    cwd: &Path,
    startup_path: Option<&str>,
) -> Result<PathBuf> {
    let Some(path_var) = startup_path else {
        return Err(RevolverError::InvalidExecutable {
            command: command.to_string(),
            reason: "bare command cannot be resolved without startup PATH"
                .to_string(),
        });
    };
    for dir in env::split_paths(path_var) {
        let base = if dir.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if dir.is_absolute() {
            dir
        } else {
            cwd.join(dir)
        };
        let candidate = normalize_absolute_path(&base.join(command));
        if is_executable_regular_file(&candidate) {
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
    #[cfg(not(unix))]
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
