//! Unit tests for CLI parsing, executable pinning, and override policies.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mcp_revolver::cli::{
    DiscoverMode, LogLevel, NotifyListChanged, ProxyConfig, is_valid_env_name,
    is_valid_env_value, parse_cli_args,
};
use mcp_revolver::error::RevolverError;
use tempfile::TempDir;

#[cfg(unix)]
fn make_executable(path: &Path, content: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).expect("write test executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");
}

#[cfg(not(unix))]
fn make_executable(path: &Path, content: &[u8]) {
    fs::write(path, content).expect("write test executable");
}

#[cfg(windows)]
fn write_minimal_pe(path: &Path) {
    let mut bytes = vec![0u8; 128];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    let e_lfanew: u32 = 0x40;
    bytes[60..64].copy_from_slice(&e_lfanew.to_le_bytes());
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    fs::write(path, bytes).expect("write minimal PE");
}

fn create_shebang_script(dir: &Path, name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let filename = if name.ends_with(".exe") {
            name.to_string()
        } else {
            format!("{name}.exe")
        };
        let path = dir.join(filename);
        write_minimal_pe(&path);
        path
    }
    #[cfg(not(windows))]
    {
        let path = dir.join(name);
        make_executable(&path, b"#!/bin/sh\nexit 0\n");
        path
    }
}

fn ambient_with_path(dir: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("PATH".to_string(), dir.display().to_string());
    env.insert("AMBIENT_ONLY".to_string(), "kept".to_string());
    env.insert("AGENTMUX_SESSION".to_string(), "s1".to_string());
    env
}

#[test]
fn parses_direct_and_proxy_alias_invocations() {
    let direct = parse_cli_args([
        "mcp-revolver",
        "--",
        "cargo",
        "run",
        "--",
        "--log-level",
        "info",
    ])
    .expect("direct invocation should parse");
    assert_eq!(
        direct.command,
        vec!["cargo", "run", "--", "--log-level", "info"]
    );
    assert_eq!(direct.tool_name, "restart_server");
    assert_eq!(direct.discover_mode, DiscoverMode::Auto);
    assert_eq!(direct.notify_list_changed, NotifyListChanged::Auto);
    assert_eq!(direct.log_level, LogLevel::Warn);
    assert_eq!(direct.shutdown_timeout_ms, 5000);
    assert_eq!(direct.startup_timeout_ms, 15000);
    assert_eq!(direct.build_timeout_ms, 120_000);

    let aliased = parse_cli_args([
        "mcp-revolver",
        "proxy",
        "--tool-name",
        "reload",
        "--",
        "my-server",
        "--flag",
    ])
    .expect("proxy alias invocation should parse");
    assert_eq!(aliased.tool_name, "reload");
    assert_eq!(aliased.command, vec!["my-server", "--flag"]);

    let cmd_named_proxy =
        parse_cli_args(["mcp-revolver", "--", "proxy", "-v"])
            .expect("command literally named proxy after -- should parse");
    assert_eq!(cmd_named_proxy.command, vec!["proxy", "-v"]);
}

#[test]
fn rejects_missing_command_and_contradictory_flags() {
    assert!(parse_cli_args(["mcp-revolver"]).is_err());
    assert!(parse_cli_args(["mcp-revolver", "--"]).is_err());
    assert!(
        parse_cli_args([
            "mcp-revolver",
            "--allow-arguments",
            "--arguments-regex",
            "^--debug$",
            "--",
            "srv",
        ])
        .is_err()
    );
    assert!(
        parse_cli_args([
            "mcp-revolver",
            "--allow-envvar-assignment",
            "--envvar-regex",
            "^AGENTMUX_.*$",
            "--",
            "srv",
        ])
        .is_err()
    );
}

#[test]
fn resolves_relative_cwd_and_rejects_missing_cwd() {
    let tmp = TempDir::new().expect("tempdir");
    let sub = tmp.path().join("subproject");
    fs::create_dir(&sub).expect("create subproject");
    let expected_name = if cfg!(windows) { "srv.exe" } else { "srv" };
    let rel_cmd = format!("./{expected_name}");
    create_shebang_script(&sub, "srv");

    let cli = parse_cli_args([
        "mcp-revolver",
        "--cwd",
        "./subproject",
        "--",
        &rel_cmd,
    ])
    .expect("parse");
    let config =
        ProxyConfig::from_cli_with_context(cli, tmp.path(), &BTreeMap::new())
            .expect("valid relative cwd");
    assert_eq!(config.cwd, fs::canonicalize(&sub).expect("canon"));
    assert_eq!(config.resolved_command, config.cwd.join(expected_name));

    let missing_cli = parse_cli_args([
        "mcp-revolver",
        "--cwd",
        "./does-not-exist",
        "--",
        "srv",
    ])
    .expect("parse");
    let err = ProxyConfig::from_cli_with_context(
        missing_cli,
        tmp.path(),
        &BTreeMap::new(),
    )
    .expect_err("missing cwd must fail");
    assert!(matches!(err, RevolverError::InvalidWorkingDirectory { .. }));
}

#[test]
fn pins_bare_command_from_operator_startup_path_and_rejects_headerless_text() {
    let tmp = TempDir::new().expect("tempdir");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).expect("mkdir bin");
    let expected = create_shebang_script(&bin_dir, "demo-server");

    let cli =
        parse_cli_args(["mcp-revolver", "--", "demo-server"]).expect("parse");
    let config = ProxyConfig::from_cli_with_context(
        cli,
        tmp.path(),
        &ambient_with_path(&bin_dir),
    )
    .expect("bare command resolved from startup PATH");
    assert!(config.resolved_command.is_absolute());
    assert_eq!(config.resolved_command, expected);
    assert_eq!(config.shutdown_timeout, Duration::from_millis(5000));

    let missing_cli =
        parse_cli_args(["mcp-revolver", "--", "no-such-binary-xyz"])
            .expect("parse");
    let err = ProxyConfig::from_cli_with_context(
        missing_cli,
        tmp.path(),
        &ambient_with_path(&bin_dir),
    )
    .expect_err("unresolvable bare command must fail");
    assert!(matches!(err, RevolverError::InvalidExecutable { .. }));

    #[cfg(unix)]
    {
        let headerless = bin_dir.join("headerless-text");
        make_executable(&headerless, b"echo should-not-run-via-sh\n");
        let text_cli =
            parse_cli_args(["mcp-revolver", "--", "headerless-text"])
                .expect("parse");
        let text_err = ProxyConfig::from_cli_with_context(
            text_cli,
            tmp.path(),
            &ambient_with_path(&bin_dir),
        )
        .expect_err("headerless executable text must fail at startup");
        assert!(matches!(text_err, RevolverError::InvalidExecutable { .. }));
    }
    #[cfg(windows)]
    {
        let bad_pe = bin_dir.join("headerless-text.exe");
        make_executable(&bad_pe, b"echo should-not-run-via-cmd\r\n");
        let text_cli =
            parse_cli_args(["mcp-revolver", "--", "headerless-text"])
                .expect("parse");
        let text_err = ProxyConfig::from_cli_with_context(
            text_cli,
            tmp.path(),
            &ambient_with_path(&bin_dir),
        )
        .expect_err("non-PE .exe must fail at startup");
        assert!(matches!(text_err, RevolverError::InvalidExecutable { .. }));
    }
}

#[test]
fn validates_timeouts_and_regex_syntax_at_startup() {
    let tmp = TempDir::new().expect("tempdir");
    create_shebang_script(tmp.path(), "srv");
    let ambient = ambient_with_path(tmp.path());

    let bad_timeout = parse_cli_args([
        "mcp-revolver",
        "--shutdown-timeout-ms",
        "50",
        "--",
        "srv",
    ])
    .expect("parse");
    assert!(matches!(
        ProxyConfig::from_cli_with_context(bad_timeout, tmp.path(), &ambient),
        Err(RevolverError::InvalidConfig(_))
    ));

    let bad_regex = parse_cli_args([
        "mcp-revolver",
        "--arguments-regex",
        "[unclosed",
        "--",
        "srv",
    ])
    .expect("parse");
    assert!(matches!(
        ProxyConfig::from_cli_with_context(bad_regex, tmp.path(), &ambient),
        Err(RevolverError::InvalidRegex {
            flag: "--arguments-regex",
            ..
        })
    ));

    let bad_env_regex = parse_cli_args([
        "mcp-revolver",
        "--envvar-regex",
        "[unclosed",
        "--",
        "srv",
    ])
    .expect("parse");
    assert!(matches!(
        ProxyConfig::from_cli_with_context(
            bad_env_regex,
            tmp.path(),
            &ambient
        ),
        Err(RevolverError::InvalidRegex {
            flag: "--envvar-regex",
            ..
        })
    ));
}

#[test]
fn enforces_runtime_only_boundary_preserving_arguments_regex() {
    let tmp = TempDir::new().expect("tempdir");
    create_shebang_script(tmp.path(), "srv");
    let ambient = ambient_with_path(tmp.path());

    // Operator startup defaults containing spaces succeed even when
    // --arguments-regex constrains runtime overrides.
    let cli = parse_cli_args([
        "mcp-revolver",
        "--arguments-regex",
        r"--log-level\s+(debug|info)",
        "--",
        "srv",
        "--config",
        "/path with spaces/cfg.toml",
    ])
    .expect("parse");
    let config = ProxyConfig::from_cli_with_context(cli, tmp.path(), &ambient)
        .expect("startup defaults not constrained by runtime regex");

    // Omitting runtime arguments returns startup defaults (stateless).
    assert_eq!(
        config.resolve_arguments(None).expect("defaults"),
        vec!["--config", "/path with spaces/cfg.toml"]
    );

    // Exact two-token match passes.
    assert_eq!(
        config
            .resolve_arguments(Some(&[
                "--log-level".to_string(),
                "debug".to_string(),
            ]))
            .expect("valid runtime args"),
        vec!["--log-level", "debug"]
    );

    // Single token with embedded space cannot masquerade as two tokens.
    assert!(matches!(
        config.resolve_arguments(Some(&["--log-level debug".to_string()])),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Control byte 0x0A rejected categorically even though pattern uses \s.
    assert!(matches!(
        config.resolve_arguments(Some(&[
            "--log-level".to_string(),
            "debug\n--evil".to_string(),
        ])),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Empty token rejected categorically.
    assert!(matches!(
        config.resolve_arguments(Some(&[String::new()])),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Non-matching value rejected.
    assert!(matches!(
        config.resolve_arguments(Some(&[
            "--log-level".to_string(),
            "trace".to_string(),
        ])),
        Err(RevolverError::PolicyViolation(_))
    ));
}

#[test]
fn enforces_default_disabled_and_unconstrained_arguments_policies() {
    let tmp = TempDir::new().expect("tempdir");
    create_shebang_script(tmp.path(), "srv");
    let ambient = ambient_with_path(tmp.path());

    let disabled_cli =
        parse_cli_args(["mcp-revolver", "--", "srv", "--default"])
            .expect("parse");
    let disabled =
        ProxyConfig::from_cli_with_context(disabled_cli, tmp.path(), &ambient)
            .expect("config");
    assert!(disabled.resolve_arguments(None).is_ok());
    assert!(matches!(
        disabled.resolve_arguments(Some(&["--debug".to_string()])),
        Err(RevolverError::PolicyViolation(_))
    ));

    let allow_cli =
        parse_cli_args(["mcp-revolver", "--allow-arguments", "--", "srv"])
            .expect("parse");
    let allowed =
        ProxyConfig::from_cli_with_context(allow_cli, tmp.path(), &ambient)
            .expect("config");
    assert_eq!(
        allowed
            .resolve_arguments(Some(&["has space".to_string()]))
            .expect("unconstrained allows spaces"),
        vec!["has space"]
    );
    assert!(matches!(
        allowed.resolve_arguments(Some(&["bad\0nul".to_string()])),
        Err(RevolverError::PolicyViolation(_))
    ));
}

#[test]
fn enforces_environment_acceptances_assignments_and_runtime_overrides() {
    assert!(is_valid_env_name("AGENTMUX_BUNDLE"));
    assert!(is_valid_env_name("_PRIVATE_1"));
    assert!(!is_valid_env_name(""));
    assert!(!is_valid_env_name("1INVALID"));
    assert!(!is_valid_env_name("BAD-NAME"));
    assert!(is_valid_env_value("hello\tworld"));
    assert!(!is_valid_env_value("bad\nvalue"));
    assert!(!is_valid_env_value("bad\0value"));

    let tmp = TempDir::new().expect("tempdir");
    create_shebang_script(tmp.path(), "srv");
    let ambient = ambient_with_path(tmp.path());

    // Duplicate --inherit-envvar rejected.
    let dup_cli = parse_cli_args([
        "mcp-revolver",
        "--inherit-envvar",
        "PATH",
        "--inherit-envvar",
        "PATH",
        "--",
        "srv",
    ])
    .expect("parse");
    assert!(matches!(
        ProxyConfig::from_cli_with_context(dup_cli, tmp.path(), &ambient),
        Err(RevolverError::InvalidConfig(_))
    ));

    // Collision between --inherit-envvar and --assign-envvar rejected.
    let collide_cli = parse_cli_args([
        "mcp-revolver",
        "--inherit-envvar",
        "AGENTMUX_SESSION",
        "--assign-envvar",
        "AGENTMUX_SESSION=dev",
        "--",
        "srv",
    ])
    .expect("parse");
    assert!(matches!(
        ProxyConfig::from_cli_with_context(collide_cli, tmp.path(), &ambient),
        Err(RevolverError::InvalidConfig(_))
    ));

    // Opt-in hermetic base + startup assignment + runtime regex overrides.
    let cli = parse_cli_args([
        "mcp-revolver",
        "--inherit-envvar",
        "PATH",
        "--inherit-envvar",
        "AGENTMUX_SESSION",
        "--assign-envvar",
        "RUST_LOG=info",
        "--envvar-regex",
        "^AGENTMUX_.*$",
        "--",
        "srv",
    ])
    .expect("parse");
    let config = ProxyConfig::from_cli_with_context(cli, tmp.path(), &ambient)
        .expect("config");

    let base = config
        .resolve_environment(&ambient, None)
        .expect("base env");
    assert!(base.contains_key("PATH"));
    assert_eq!(base.get("AGENTMUX_SESSION").map(String::as_str), Some("s1"));
    assert_eq!(base.get("RUST_LOG").map(String::as_str), Some("info"));
    assert!(!base.contains_key("AMBIENT_ONLY"));

    // Runtime assign + null deletion validated by --envvar-regex.
    let mut overrides = BTreeMap::new();
    overrides.insert("AGENTMUX_BUNDLE".to_string(), Some("qa".to_string()));
    overrides.insert("AGENTMUX_SESSION".to_string(), None);
    let overridden = config
        .resolve_environment(&ambient, Some(&overrides))
        .expect("allowed overrides");
    assert_eq!(
        overridden.get("AGENTMUX_BUNDLE").map(String::as_str),
        Some("qa")
    );
    assert!(!overridden.contains_key("AGENTMUX_SESSION"));
    assert_eq!(overridden.get("RUST_LOG").map(String::as_str), Some("info"));

    // Disallowed runtime key (including baseline RUST_LOG or LD_PRELOAD)
    // rejected.
    let mut disallowed = BTreeMap::new();
    disallowed.insert("LD_PRELOAD".to_string(), Some("/tmp/x.so".to_string()));
    assert!(matches!(
        config.resolve_environment(&ambient, Some(&disallowed)),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Disallowed null deletion also rejected by --envvar-regex.
    let mut disallowed_del = BTreeMap::new();
    disallowed_del.insert("RUST_LOG".to_string(), None);
    assert!(matches!(
        config.resolve_environment(&ambient, Some(&disallowed_del)),
        Err(RevolverError::PolicyViolation(_))
    ));
}
