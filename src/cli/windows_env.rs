//! Windows UTF-16 ordinal case-insensitive environment handling, native
//! `GetEnvironmentStringsW` capture, `CREATE_UNICODE_ENVIRONMENT` block
//! serialization, and standard MSVC / `CommandLineToArgvW` command-line
//! quoting.

use std::cmp::Ordering;

use crate::error::{Result, RevolverError};

/// Compares two UTF-16 code-unit slices using Windows ordinal case-insensitive
/// ordering (`CompareStringOrdinal(..., bIgnoreCase = TRUE)`).
///
/// On Windows, delegates directly to Win32 `CompareStringOrdinal`. On non-Windows
/// platforms, applies the equivalent BMP ordinal uppercase comparison so
/// cross-platform unit tests exercise the same ordering and equivalence rules.
#[must_use]
pub fn compare_utf16_ordinal_ignore_case(
    lhs: &[u16],
    rhs: &[u16],
) -> Ordering {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{
            CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN,
            CompareStringOrdinal,
        };

        if let (Ok(lhs_len), Ok(rhs_len)) =
            (i32::try_from(lhs.len()), i32::try_from(rhs.len()))
        {
            // SAFETY: Both pointers are valid for their respective UTF-16
            // slice lengths (or dangling non-null when length is 0, which
            // CompareStringOrdinal handles when explicit lengths are given).
            let res = unsafe {
                CompareStringOrdinal(
                    lhs.as_ptr(),
                    lhs_len,
                    rhs.as_ptr(),
                    rhs_len,
                    1,
                )
            };
            match res {
                CSTR_LESS_THAN => return Ordering::Less,
                CSTR_EQUAL => return Ordering::Equal,
                CSTR_GREATER_THAN => return Ordering::Greater,
                _ => {},
            }
        }
    }
    compare_utf16_ordinal_ignore_case_portable(lhs, rhs)
}

/// Portable UTF-16 ordinal case-insensitive comparator matching Win32
/// `CompareStringOrdinal(..., bIgnoreCase = TRUE)` across ASCII, BMP Unicode,
/// and unpaired UTF-16 surrogates.
#[must_use]
pub fn compare_utf16_ordinal_ignore_case_portable(
    lhs: &[u16],
    rhs: &[u16],
) -> Ordering {
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        let ord = uppercase_bmp_code_unit(a).cmp(&uppercase_bmp_code_unit(b));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    lhs.len().cmp(&rhs.len())
}

fn uppercase_bmp_code_unit(unit: u16) -> u16 {
    if let Ok(byte) = u8::try_from(unit)
        && byte.is_ascii()
    {
        return u16::from(byte.to_ascii_uppercase());
    }
    let Some(ch) = char::from_u32(u32::from(unit)) else {
        // Preserve unpaired surrogates verbatim.
        return unit;
    };
    let mut upper = ch.to_uppercase();
    let Some(first) = upper.next() else {
        return unit;
    };
    if upper.next().is_some() {
        // CompareStringOrdinal uses 1:1 BMP uppercase mapping only.
        return unit;
    }
    u16::try_from(u32::from(first)).unwrap_or(unit)
}

/// Reports whether two UTF-16 environment variable names are equivalent under
/// Windows ordinal case-insensitive comparison.
#[must_use]
pub fn eq_utf16_ordinal_ignore_case(lhs: &[u16], rhs: &[u16]) -> bool {
    compare_utf16_ordinal_ignore_case(lhs, rhs) == Ordering::Equal
}

/// Reports whether two UTF-8 strings are equivalent under Windows UTF-16
/// ordinal case-insensitive comparison.
#[must_use]
pub fn eq_str_windows_env(lhs: &str, rhs: &str) -> bool {
    if lhs.is_ascii() && rhs.is_ascii() {
        return lhs.eq_ignore_ascii_case(rhs);
    }
    let a: Vec<u16> = lhs.encode_utf16().collect();
    let b: Vec<u16> = rhs.encode_utf16().collect();
    eq_utf16_ordinal_ignore_case(&a, &b)
}

/// Encodes a Rust string slice into a UTF-16 code-unit vector without a
/// trailing NUL terminator.
#[must_use]
pub fn str_to_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Parses a double-NUL-terminated Windows UTF-16 environment block into
/// ordered `(name_u16, value_u16)` pairs without UTF-8 conversion.
///
/// Preserves `=X:` drive-cwd pseudo-variables (splitting on the first `=` at
/// index `>= 1`), non-ASCII Unicode variable names, and unpaired surrogates.
/// Anomalous duplicate equivalent entries are deduplicated deterministically
/// in native enumeration order (last-wins).
#[must_use]
pub fn parse_windows_env_block_utf16(
    raw: &[u16],
) -> Vec<(Vec<u16>, Vec<u16>)> {
    let mut entries: Vec<(Vec<u16>, Vec<u16>)> = Vec::new();
    let mut pos = 0;
    while pos < raw.len() {
        let Some(rel_nul) = raw[pos..].iter().position(|&c| c == 0) else {
            break;
        };
        if rel_nul == 0 {
            break;
        }
        let item = &raw[pos..pos + rel_nul];
        pos += rel_nul + 1;

        // Split on the first '=' after index 0 so '=C:=C:\dir' keeps '=C:' as
        // the variable name.
        if item.len() < 2 {
            continue;
        }
        let Some(rel_eq) =
            item[1..].iter().position(|&c| c == u16::from(b'='))
        else {
            continue;
        };
        let eq_idx = rel_eq + 1;
        let name = item[..eq_idx].to_vec();
        let value = item[eq_idx + 1..].to_vec();
        upsert_utf16_env_entry(&mut entries, name, value);
    }
    entries
}

/// Inserts or replaces an entry in `entries` using Windows UTF-16 ordinal
/// case-insensitive key equivalence, preserving native order for existing keys
/// while updating both spelling and value to the newer entry.
pub(crate) fn upsert_utf16_env_entry(
    entries: &mut Vec<(Vec<u16>, Vec<u16>)>,
    name: Vec<u16>,
    value: Vec<u16>,
) {
    if let Some(existing) = entries
        .iter_mut()
        .find(|(k, _)| eq_utf16_ordinal_ignore_case(k, &name))
    {
        *existing = (name, value);
    } else {
        entries.push((name, value));
    }
}

/// Removes any entry matching `name` under Windows UTF-16 ordinal
/// case-insensitive key equivalence.
pub(crate) fn remove_utf16_env_entry(
    entries: &mut Vec<(Vec<u16>, Vec<u16>)>,
    name: &[u16],
) {
    entries.retain(|(k, _)| !eq_utf16_ordinal_ignore_case(k, name));
}

/// Looks up a variable value in a native UTF-16 environment list using
/// Windows ordinal case-insensitive comparison.
#[must_use]
pub fn find_utf16_env_value<'a>(
    entries: &'a [(Vec<u16>, Vec<u16>)],
    name: &str,
) -> Option<&'a [u16]> {
    let target = str_to_utf16(name);
    entries
        .iter()
        .find(|(k, _)| eq_utf16_ordinal_ignore_case(k, &target))
        .map(|(_, v)| v.as_slice())
}

/// Captures the current Windows process's native environment directly via
/// `GetEnvironmentStringsW` without UTF-8 conversion or panicking on unpaired
/// UTF-16 surrogates.
///
/// # Errors
///
/// Returns [`RevolverError::InvalidConfig`] if `GetEnvironmentStringsW`
/// returns a null pointer.
#[cfg(windows)]
pub fn capture_native_windows_env() -> Result<Vec<(Vec<u16>, Vec<u16>)>> {
    use windows_sys::Win32::System::Environment::{
        FreeEnvironmentStringsW, GetEnvironmentStringsW,
    };

    struct EnvStringsGuard(*mut u16);

    impl Drop for EnvStringsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `GetEnvironmentStringsW`
                // and has not been freed yet.
                unsafe {
                    let _ = FreeEnvironmentStringsW(self.0);
                }
            }
        }
    }

    // SAFETY: `GetEnvironmentStringsW` takes no parameters and returns a
    // double-NUL-terminated wide string block owned by the caller until freed
    // with `FreeEnvironmentStringsW`.
    let raw_ptr = unsafe { GetEnvironmentStringsW() };
    if raw_ptr.is_null() {
        return Err(RevolverError::InvalidConfig(
            "GetEnvironmentStringsW returned null".to_string(),
        ));
    }
    let _guard = EnvStringsGuard(raw_ptr);

    let mut len = 0usize;
    loop {
        // SAFETY: Windows guarantees the returned block is terminated by a
        // double NUL (`0, 0`) (or an empty block starting with `0`).
        let first = unsafe { *raw_ptr.add(len) };
        if first == 0 {
            len += 1;
            // Include the final terminating NUL so the slice ends with double
            // NUL when non-empty, or single NUL for empty block.
            break;
        }
        while unsafe { *raw_ptr.add(len) } != 0 {
            len += 1;
        }
        len += 1;
    }
    // SAFETY: `raw_ptr` is valid for `len` `u16` elements up through the
    // terminating NUL.
    let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
    Ok(parse_windows_env_block_utf16(slice))
}

/// Serializes UTF-16 `(name, value)` environment pairs into a sorted,
/// double-NUL-terminated `CREATE_UNICODE_ENVIRONMENT` block.
///
/// Deduplicates equivalent keys in input order (last-wins) and sorts entries
/// using [`compare_utf16_ordinal_ignore_case`].
///
/// # Errors
///
/// Returns [`RevolverError::InvalidConfig`] if any variable name is empty,
/// contains `=` after index 0, or if any name or value contains an embedded
/// NUL (`0x0000`).
pub fn serialize_windows_env_block_utf16(
    entries: &[(Vec<u16>, Vec<u16>)],
) -> Result<Vec<u16>> {
    let mut deduped: Vec<(Vec<u16>, Vec<u16>)> =
        Vec::with_capacity(entries.len());
    for (name, value) in entries {
        if name.is_empty() {
            return Err(RevolverError::InvalidConfig(
                "Windows environment variable name must not be empty"
                    .to_string(),
            ));
        }
        if name.contains(&0) || value.contains(&0) {
            return Err(RevolverError::InvalidConfig(
                "Windows environment variable name and value must not contain \
                 NUL"
                    .to_string(),
            ));
        }
        if name[1..].contains(&u16::from(b'=')) {
            return Err(RevolverError::InvalidConfig(
                "Windows environment variable name must not contain '='"
                    .to_string(),
            ));
        }
        upsert_utf16_env_entry(&mut deduped, name.clone(), value.clone());
    }
    deduped.sort_by(|(a, _), (b, _)| compare_utf16_ordinal_ignore_case(a, b));

    let mut block = Vec::new();
    for (name, value) in &deduped {
        block.extend_from_slice(name);
        block.push(u16::from(b'='));
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Quotes a single argument token using standard Microsoft C/C++ runtime
/// (UCRT/MSVC) / `CommandLineToArgvW` command-line rules.
#[must_use]
pub fn quote_windows_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quotes = arg.chars().any(|ch| {
        matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0B' | '\x0C' | '"')
    });
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds a full Windows `lpCommandLine` string (`argv[0]` plus arguments)
/// encoded according to standard MSVC / `CommandLineToArgvW` quoting rules.
#[must_use]
pub fn build_windows_command_line(
    executable: &str,
    args: &[String],
) -> String {
    let mut cmd = quote_windows_arg(executable);
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_arg(arg));
    }
    cmd
}
