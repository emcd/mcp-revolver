//! Cross-platform unit tests for Windows executable pinning, MSVC `argv`
//! quoting, native UTF-16 environment resolution/serialization, and
//! single-pass duplicate-aware JSON-RPC client frame intake.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use mcp_revolver::cli::{
    ProxyConfig, build_windows_command_line,
    compare_utf16_ordinal_ignore_case, is_ambiguous_windows_relative_path,
    is_strictly_absolute_windows_path, parse_cli_args,
    parse_windows_env_block_utf16, quote_windows_arg,
    resolve_windows_bare_candidate_name, serialize_windows_env_block_utf16,
    str_to_utf16, validate_windows_startup_environment,
    verify_windows_pe_file,
};
use mcp_revolver::protocol::parse_client_frame;

/// Reference parser implementing Microsoft C/C++ runtime (MSVC /
/// `CommandLineToArgvW`) argument tokenization for quoting round-trip checks.
fn parse_msvc_args(cmdline: &str) -> Vec<String> {
    let mut args = Vec::new();
    let chars: Vec<char> = cmdline.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let mut arg = String::new();
        let mut in_quotes = false;
        while i < chars.len() {
            if chars[i] == '\\' {
                let mut bs = 0;
                while i < chars.len() && chars[i] == '\\' {
                    bs += 1;
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    for _ in 0..(bs / 2) {
                        arg.push('\\');
                    }
                    if bs % 2 == 1 {
                        arg.push('"');
                    } else if in_quotes
                        && i + 1 < chars.len()
                        && chars[i + 1] == '"'
                    {
                        arg.push('"');
                        i += 1;
                    } else {
                        in_quotes = !in_quotes;
                    }
                    i += 1;
                } else {
                    for _ in 0..bs {
                        arg.push('\\');
                    }
                }
            } else if chars[i] == '"' {
                if in_quotes && i + 1 < chars.len() && chars[i + 1] == '"' {
                    arg.push('"');
                    i += 2;
                } else {
                    in_quotes = !in_quotes;
                    i += 1;
                }
            } else if !in_quotes && matches!(chars[i], ' ' | '\t') {
                break;
            } else {
                arg.push(chars[i]);
                i += 1;
            }
        }
        args.push(arg);
    }
    args
}

fn write_minimal_pe(path: &Path) {
    let mut bytes = vec![0u8; 128];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    let e_lfanew: u32 = 0x40;
    bytes[60..64].copy_from_slice(&e_lfanew.to_le_bytes());
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    fs::write(path, bytes).expect("write minimal PE");
}

#[test]
fn verifies_windows_pe_files_and_rejects_scripts_and_non_pe() {
    let dir = tempfile::tempdir().expect("tempdir");

    let valid_exe = dir.path().join("demo.exe");
    write_minimal_pe(&valid_exe);
    assert!(verify_windows_pe_file("demo.exe", &valid_exe).is_ok());

    let uppercase_exe = dir.path().join("DEMO.EXE");
    write_minimal_pe(&uppercase_exe);
    assert!(verify_windows_pe_file("DEMO.EXE", &uppercase_exe).is_ok());

    let fake_exe = dir.path().join("fake.exe");
    fs::write(&fake_exe, b"@echo off\r\necho hijacked\r\n")
        .expect("write fake exe");
    assert!(verify_windows_pe_file("fake.exe", &fake_exe).is_err());

    let bad_offset_exe = dir.path().join("bad_offset.exe");
    let mut bad = vec![0u8; 128];
    bad[0..2].copy_from_slice(b"MZ");
    bad[60..64].copy_from_slice(&0xFFFF_u32.to_le_bytes());
    fs::write(&bad_offset_exe, bad).expect("write bad offset exe");
    assert!(
        verify_windows_pe_file("bad_offset.exe", &bad_offset_exe).is_err()
    );

    for ext in ["bat", "cmd", "pif", "ps1", "vbs", "js"] {
        let script = dir.path().join(format!("run.{ext}"));
        write_minimal_pe(&script);
        assert!(
            verify_windows_pe_file(&format!("run.{ext}"), &script).is_err(),
            "extension .{ext} must be rejected even with PE bytes"
        );
        assert!(
            resolve_windows_bare_candidate_name(&format!("run.{ext}"))
                .is_err(),
            "bare candidate .{ext} must be rejected"
        );
    }

    assert_eq!(
        resolve_windows_bare_candidate_name("python").expect("bare name"),
        "python.exe"
    );
    assert_eq!(
        resolve_windows_bare_candidate_name("python.EXE").expect("exe name"),
        "python.EXE"
    );

    // Drive-relative and drive-less root-relative Windows paths are ambiguous
    // and never strictly absolute.
    for ambiguous in [
        "C:backend.exe",
        "c:sub\\backend.exe",
        "C:",
        "\\bin\\backend.exe",
        "/bin/backend.exe",
    ] {
        assert!(
            is_ambiguous_windows_relative_path(ambiguous),
            "{ambiguous} must be classified as ambiguous Windows relative"
        );
        assert!(
            !is_strictly_absolute_windows_path(ambiguous),
            "{ambiguous} must not be classified as strictly absolute"
        );
    }
    for strict_abs in [
        r"C:\bin\backend.exe",
        "C:/bin/backend.exe",
        r"\\?\C:\bin\backend.exe",
        r"\\server\share\backend.exe",
    ] {
        assert!(
            !is_ambiguous_windows_relative_path(strict_abs),
            "{strict_abs} must not be classified as ambiguous"
        );
        assert!(
            is_strictly_absolute_windows_path(strict_abs),
            "{strict_abs} must be classified as strictly absolute"
        );
    }
    assert!(!is_ambiguous_windows_relative_path(r".\backend.exe"));
    assert!(!is_strictly_absolute_windows_path(r".\backend.exe"));
}

#[test]
fn quotes_windows_argv_and_roundtrips_under_msvc_rules() {
    let exe = r"C:\Program Files\Demo App\server.exe";
    let args = vec![
        String::new(),
        "simple".to_string(),
        "two words".to_string(),
        "tab\there".to_string(),
        r#"quote"inside"#.to_string(),
        r#"trailing\slash\"#.to_string(),
        r#"multi\\\""#.to_string(),
        r"C:\path with spaces\".to_string(),
        "& | %PATH% ^ > <".to_string(),
        "unicøde-arg".to_string(),
    ];
    let cmdline = build_windows_command_line(exe, &args);
    let mut expected = vec![exe.to_string()];
    expected.extend(args.clone());
    assert_eq!(parse_msvc_args(&cmdline), expected);
    assert_eq!(quote_windows_arg(""), "\"\"");
}

#[test]
fn parses_and_serializes_native_utf16_windows_env_preserving_drive_and_surrogates()
 {
    // Include '=C:' drive-cwd entry, Unicode key, unpaired UTF-16 surrogate
    // value, and an anomalous duplicate ambient key ('Path' then 'PATH').
    let mut raw: Vec<u16> = Vec::new();
    raw.extend(str_to_utf16("=C:=C:\\work"));
    raw.push(0);
    raw.extend(str_to_utf16("Path=C:\\old"));
    raw.push(0);
    raw.extend(str_to_utf16("Ümlaut=val1"));
    raw.push(0);
    raw.extend(str_to_utf16("BAD_SURROGATE="));
    raw.push(0xD800); // Unpaired UTF-16 high surrogate (invalid UTF-8).
    raw.push(0);
    raw.extend(str_to_utf16("PATH=C:\\new"));
    raw.push(0);
    raw.push(0);

    let parsed = parse_windows_env_block_utf16(&raw);
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0], (str_to_utf16("=C:"), str_to_utf16("C:\\work")));
    // Native enumeration order last-wins replaces 'Path' with 'PATH=C:\new'.
    assert_eq!(parsed[1], (str_to_utf16("PATH"), str_to_utf16("C:\\new")));
    assert_eq!(parsed[2], (str_to_utf16("Ümlaut"), str_to_utf16("val1")));
    assert_eq!(parsed[3], (str_to_utf16("BAD_SURROGATE"), vec![0xD800]));

    let serialized =
        serialize_windows_env_block_utf16(&parsed).expect("serialize");
    assert!(serialized.ends_with(&[0, 0]));
    let reparsed = parse_windows_env_block_utf16(&serialized);
    assert_eq!(reparsed.len(), 4);
    // Verify strictly sorted by CompareStringOrdinal-equivalent order.
    for window in reparsed.windows(2) {
        assert!(
            compare_utf16_ordinal_ignore_case(&window[0].0, &window[1].0)
                .is_lt()
        );
    }
    // Verify unpaired surrogate survived untouched without UTF-8 conversion.
    assert!(
        reparsed.iter().any(
            |(k, v)| *k == str_to_utf16("BAD_SURROGATE") && *v == [0xD800]
        )
    );
    // Verify '=C:' drive-cwd entry survived untouched.
    assert!(
        reparsed.iter().any(|(k, v)| *k == str_to_utf16("=C:")
            && *v == str_to_utf16("C:\\work"))
    );
}

#[test]
fn enforces_windows_env_collisions_conflicts_and_spelling_regex() {
    assert!(
        validate_windows_startup_environment(
            &["Path".to_string()],
            &["PATH=C:\\bin".to_string()],
        )
        .is_err()
    );
    assert!(
        validate_windows_startup_environment(
            &[],
            &["Foo=1".to_string(), "FOO=2".to_string()],
        )
        .is_err()
    );
    assert!(
        validate_windows_startup_environment(
            &["Path".to_string(), "PATH".to_string()],
            &[],
        )
        .is_err()
    );

    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    let exe_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("srv");
        fs::write(&p, "#!/bin/sh\nexit 0\n").expect("write");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))
            .expect("chmod");
        p
    };
    #[cfg(windows)]
    let exe_path = {
        let p = dir.path().join("srv.exe");
        write_minimal_pe(&p);
        p
    };

    let cli = parse_cli_args([
        "mcp-revolver",
        "--envvar-regex",
        "^APP_.*$",
        "--assign-envvar",
        "APP_DEFAULT=base",
        "--",
        exe_path.to_str().expect("utf8 path"),
    ])
    .expect("parse");
    let cfg =
        ProxyConfig::from_cli_with_context(cli, dir.path(), &BTreeMap::new())
            .expect("config");

    let native_ambient = vec![
        (str_to_utf16("=C:"), str_to_utf16("C:\\work")),
        (str_to_utf16("Path"), str_to_utf16("C:\\Windows")),
        (str_to_utf16("App_Flag"), str_to_utf16("old")),
        (str_to_utf16("RAW_UTF16"), vec![0xD801]),
    ];

    // Equivalent-spelling override and null deletion deduplicate cleanly.
    let resolved = cfg
        .resolve_windows_environment_utf16(
            &native_ambient,
            Some(&[
                ("APP_FLAG".to_string(), None),
                ("APP_NEW".to_string(), Some("fresh".to_string())),
            ]),
        )
        .expect("resolve utf16");
    assert!(!resolved.iter().any(|(k, _)| *k == str_to_utf16("App_Flag")
        || *k == str_to_utf16("APP_FLAG")));
    assert!(resolved.iter().any(|(k, v)| {
        *k == str_to_utf16("APP_NEW") && *v == str_to_utf16("fresh")
    }));
    assert!(
        resolved
            .iter()
            .any(|(k, v)| *k == str_to_utf16("RAW_UTF16") && *v == [0xD801])
    );

    // Spelling-based regex rejects lowercase 'app_flag' against '^APP_.*$'.
    assert!(
        cfg.resolve_windows_environment_utf16(
            &native_ambient,
            Some(&[("app_flag".to_string(), Some("x".to_string()))]),
        )
        .is_err()
    );

    // Runtime equivalent-key conflicts (set/set and set/null) are refused.
    let cli_allow = parse_cli_args([
        "mcp-revolver",
        "--allow-envvar-assignment",
        "--",
        exe_path.to_str().expect("utf8 path"),
    ])
    .expect("parse");
    let cfg_allow = ProxyConfig::from_cli_with_context(
        cli_allow,
        dir.path(),
        &BTreeMap::new(),
    )
    .expect("config");

    assert!(
        cfg_allow
            .resolve_windows_environment_utf16(
                &native_ambient,
                Some(&[
                    ("App_Flag".to_string(), Some("1".to_string())),
                    ("APP_FLAG".to_string(), Some("2".to_string())),
                ]),
            )
            .is_err()
    );
    assert!(
        cfg_allow
            .resolve_windows_environment_utf16(
                &native_ambient,
                Some(&[
                    ("App_Flag".to_string(), Some("1".to_string())),
                    ("APP_FLAG".to_string(), None),
                ]),
            )
            .is_err()
    );
}

#[test]
fn detects_duplicate_raw_frame_keys_after_json_escape_decoding() {
    let raw_dup = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"APP_FLAG":"1","APP_FLAG":null}}}}"#;
    let parsed = parse_client_frame(raw_dup).expect("valid json");
    assert!(parsed.targets_tool("restart_server"));
    assert!(parsed.duplicate_key_error.is_some());

    // Unicode JSON escape '\u0041' decodes to 'A', colliding with 'APP_FLAG'.
    let escaped_dup = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"\u0041PP_FLAG":"1","APP_FLAG":null}}}}"#;
    let parsed_esc = parse_client_frame(escaped_dup).expect("valid json");
    assert!(parsed_esc.targets_tool("restart_server"));
    assert!(parsed_esc.duplicate_key_error.is_some());

    // Ambiguous enclosing 'environment' and 'params' objects are caught.
    let dup_env_obj = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"A":"1"},"environment":{"B":"2"}}}}"#;
    let parsed_env = parse_client_frame(dup_env_obj).expect("valid json");
    assert!(parsed_env.targets_tool("restart_server"));
    assert!(parsed_env.duplicate_key_error.is_some());

    let dup_params = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"restart_server"},"params":{"name":"other_tool"}}"#;
    let parsed_params = parse_client_frame(dup_params).expect("valid json");
    assert!(parsed_params.targets_tool("restart_server"));
    assert!(parsed_params.duplicate_key_error.is_some());

    // Valid frame has no duplicate error.
    let clean = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"APP_FLAG":"1"}}}}"#;
    let parsed_clean = parse_client_frame(clean).expect("valid json");
    assert!(parsed_clean.targets_tool("restart_server"));
    assert!(parsed_clean.duplicate_key_error.is_none());
}
