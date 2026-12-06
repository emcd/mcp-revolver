//! Unit tests for CLI parsing, executable pinning, and override policies.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mcp_revolver::cli::{
    DirectoryPolicy, DiscoverMode, LogLevel, NotifyListChanged, ProxyConfig,
    is_ambiguous_windows_relative_path, is_valid_env_name, is_valid_env_value,
    parse_cli_args, validate_windows_cmd_safe_canonical_path,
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
    assert_eq!(
        fs::canonicalize(&config.cwd).expect("canon config.cwd"),
        fs::canonicalize(&sub).expect("canon sub")
    );
    #[cfg(windows)]
    assert!(
        !config.cwd.to_string_lossy().starts_with(r"\\?\"),
        "safe local Windows cwd should be de-verbatimized: {}",
        config.cwd.display()
    );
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

#[test]
fn parses_cd_aliases_and_rejects_allow_cd_constraint_conflict() {
    let short = parse_cli_args(["mcp-revolver", "-C", "./wt1", "--", "srv"])
        .expect("-C should parse");
    assert_eq!(short.cwd, Some(PathBuf::from("./wt1")));
    assert!(!short.allow_cd);
    assert!(short.cd_constraints.is_empty());

    let long_cd =
        parse_cli_args(["mcp-revolver", "--cd", "./wt2", "--", "srv"])
            .expect("--cd should parse");
    assert_eq!(long_cd.cwd, Some(PathBuf::from("./wt2")));

    let alias_cwd =
        parse_cli_args(["mcp-revolver", "--cwd", "./wt3", "--", "srv"])
            .expect("--cwd alias should parse");
    assert_eq!(alias_cwd.cwd, Some(PathBuf::from("./wt3")));

    let allow = parse_cli_args(["mcp-revolver", "--allow-cd", "--", "srv"])
        .expect("--allow-cd should parse");
    assert!(allow.allow_cd);

    let multi = parse_cli_args([
        "mcp-revolver",
        "--cd-constraint",
        "/root-a",
        "--cd-constraint",
        "/root-b",
        "--",
        "srv",
    ])
    .expect("repeatable --cd-constraint should parse");
    assert_eq!(
        multi.cd_constraints,
        vec![PathBuf::from("/root-a"), PathBuf::from("/root-b")]
    );

    assert!(
        parse_cli_args([
            "mcp-revolver",
            "--allow-cd",
            "--cd-constraint",
            ".",
            "--",
            "srv",
        ])
        .is_err(),
        "--allow-cd and --cd-constraint must be mutually exclusive"
    );
}

#[test]
fn enforces_directory_policy_constraints_stateless_reversion_and_escapes() {
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let root_a = workspace.join("root-a");
    let repo = root_a.join("repo");
    let nested = root_a.join("nested");
    let wt2 = nested.join("wt2");
    let root_b = workspace.join("root-b");
    let outside = tmp.path().join("outside");
    let startup_out = tmp.path().join("startup-outside");
    let file_path = root_a.join("not-a-dir.txt");
    for d in [&repo, &wt2, &root_b, &outside, &startup_out] {
        fs::create_dir_all(d).expect("mkdir");
    }
    fs::write(&file_path, b"hello").expect("write file");
    create_shebang_script(tmp.path(), "srv");
    let ambient = ambient_with_path(tmp.path());

    // Disabled by default.
    let disabled_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        "./workspace/root-a/repo",
        "--",
        "srv",
    ])
    .expect("parse");
    let disabled =
        ProxyConfig::from_cli_with_context(disabled_cli, tmp.path(), &ambient)
            .expect("config");
    assert_eq!(disabled.directory_policy, DirectoryPolicy::Disabled);
    assert_eq!(
        disabled.resolve_directory(None).expect("omitted ok"),
        disabled.cwd
    );
    assert!(matches!(
        disabled.resolve_directory(Some(".")),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Relative `--cd-constraint .` resolves against resolved `-C`, not process
    // `base_cwd`.
    let rel_root_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        "./workspace/root-a/repo",
        "--cd-constraint",
        ".",
        "--",
        "srv",
    ])
    .expect("parse");
    let rel_root =
        ProxyConfig::from_cli_with_context(rel_root_cli, tmp.path(), &ambient)
            .expect("relative constraint resolves against -C");
    assert_eq!(
        rel_root.directory_policy,
        DirectoryPolicy::Constrained(vec![
            fs::canonicalize(&repo).expect("canon repo")
        ])
    );
    assert!(rel_root.resolve_directory(Some(".")).is_ok());
    assert!(matches!(
        rel_root.resolve_directory(Some("../nested/wt2")),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Startup `-C` is unconstrained even when outside `--cd-constraint`;
    // omitting runtime directory reverts to startup cwd, while an explicit
    // runtime override pointing to startup cwd is rejected.
    let startup_out_str = startup_out.to_string_lossy().into_owned();
    let root_a_str = root_a.to_string_lossy().into_owned();
    let root_b_str = root_b.to_string_lossy().into_owned();
    let constrained_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        &startup_out_str,
        "--cd-constraint",
        &root_a_str,
        "--cd-constraint",
        &root_b_str,
        "--",
        "srv",
    ])
    .expect("parse");
    let constrained = ProxyConfig::from_cli_with_context(
        constrained_cli,
        tmp.path(),
        &ambient,
    )
    .expect("startup -C outside --cd-constraint must succeed");
    assert_eq!(
        constrained
            .resolve_directory(None)
            .expect("omitted reverts"),
        constrained.cwd
    );
    assert!(matches!(
        constrained.resolve_directory(Some(".")),
        Err(RevolverError::PolicyViolation(_))
    ));
    let in_a = constrained
        .resolve_directory(Some(&wt2.to_string_lossy()))
        .expect("wt2 under root-a allowed");
    assert_eq!(
        fs::canonicalize(&in_a).expect("canon"),
        fs::canonicalize(&wt2).expect("canon")
    );
    let in_b = constrained
        .resolve_directory(Some(&root_b_str))
        .expect("root-b allowed via disjunction");
    assert_eq!(
        fs::canonicalize(&in_b).expect("canon"),
        fs::canonicalize(&root_b).expect("canon")
    );
    assert!(matches!(
        constrained.resolve_directory(Some(&outside.to_string_lossy())),
        Err(RevolverError::PolicyViolation(_))
    ));
    assert!(matches!(
        constrained.resolve_directory(Some("")),
        Err(RevolverError::PolicyViolation(_))
    ));
    assert!(matches!(
        constrained.resolve_directory(Some("bad\0dir")),
        Err(RevolverError::PolicyViolation(_))
    ));
    assert!(matches!(
        constrained.resolve_directory(Some(&file_path.to_string_lossy())),
        Err(RevolverError::PolicyViolation(_))
    ));

    // Relative runtime directory resolves against fixed startup cwd and rejects
    // `..` traversal and symlink escapes.
    let fixed_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        &repo.to_string_lossy(),
        "--cd-constraint",
        &root_a_str,
        "--",
        "srv",
    ])
    .expect("parse");
    let fixed =
        ProxyConfig::from_cli_with_context(fixed_cli, tmp.path(), &ambient)
            .expect("config");
    let first = fixed
        .resolve_directory(Some("../nested/wt2"))
        .expect("first relative resolve");
    let second = fixed
        .resolve_directory(Some("../nested/wt2"))
        .expect("second relative resolve does not chain");
    assert_eq!(first, second);
    assert_eq!(
        fs::canonicalize(&first).expect("canon"),
        fs::canonicalize(&wt2).expect("canon")
    );
    assert_eq!(
        fixed.resolve_directory(None).expect("stateless revert"),
        fixed.cwd
    );
    assert!(matches!(
        fixed.resolve_directory(Some("../../../outside")),
        Err(RevolverError::PolicyViolation(_))
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let escape_link = root_a.join("escape-link");
        symlink(&outside, &escape_link).expect("create escape symlink");
        assert!(matches!(
            fixed.resolve_directory(Some("../escape-link")),
            Err(RevolverError::PolicyViolation(_))
        ));
    }

    // Empty `--cd-constraint ""` is rejected by clap at parse time, and a
    // programmatically constructed empty `PathBuf` fails config validation.
    assert!(
        parse_cli_args(["mcp-revolver", "--cd-constraint", "", "--", "srv"])
            .is_err()
    );
    let mut empty_cli =
        parse_cli_args(["mcp-revolver", "--", "srv"]).expect("parse");
    empty_cli.cd_constraints.push(PathBuf::new());
    assert!(matches!(
        ProxyConfig::from_cli_with_context(empty_cli, tmp.path(), &ambient),
        Err(RevolverError::InvalidWorkingDirectory { .. })
    ));

    // Invalid startup `--cd-constraint` values fail closed.
    for bad in [
        tmp.path()
            .join("does-not-exist")
            .to_string_lossy()
            .into_owned(),
        file_path.to_string_lossy().into_owned(),
        "has\0nul".to_string(),
    ] {
        let cli = parse_cli_args([
            "mcp-revolver",
            "--cd-constraint",
            &bad,
            "--",
            "srv",
        ])
        .expect("parse");
        assert!(
            matches!(
                ProxyConfig::from_cli_with_context(cli, tmp.path(), &ambient),
                Err(RevolverError::InvalidWorkingDirectory { .. })
            ),
            "expected InvalidWorkingDirectory for constraint {bad:?}"
        );
    }
}

#[test]
fn resolves_explicit_relative_vs_pinned_commands_including_parent_traversal() {
    let tmp = TempDir::new().expect("tempdir");
    let main_dir = tmp.path().join("main");
    let wt2_dir = tmp.path().join("wt2");
    let empty_dir = tmp.path().join("empty");
    let shared_dir = tmp.path().join("shared");
    for d in [
        main_dir.join("bin"),
        wt2_dir.join("bin"),
        empty_dir.clone(),
        shared_dir.clone(),
    ] {
        fs::create_dir_all(&d).expect("mkdir");
    }
    let bin_name = if cfg!(windows) { "srv.exe" } else { "srv" };
    let rel_cmd = format!("./bin/{bin_name}");
    create_shebang_script(&main_dir.join("bin"), "srv");
    create_shebang_script(&wt2_dir.join("bin"), "srv");
    create_shebang_script(&shared_dir, "srv");

    // Explicit relative command re-resolves on override and preflights on both
    // omitted and overridden restarts.
    let rel_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        &main_dir.to_string_lossy(),
        "--allow-cd",
        "--",
        &rel_cmd,
    ])
    .expect("parse");
    let rel_cfg = ProxyConfig::from_cli_with_context(
        rel_cli,
        tmp.path(),
        &BTreeMap::new(),
    )
    .expect("relative command config");
    assert_eq!(rel_cfg.relative_command, Some(PathBuf::from(&rel_cmd)));

    let wt2_resolved = rel_cfg
        .resolve_command_for_directory(&wt2_dir, true)
        .expect("wt2 relative binary valid");
    assert_eq!(wt2_resolved, wt2_dir.join("bin").join(bin_name));

    assert!(matches!(
        rel_cfg.resolve_command_for_directory(&empty_dir, true),
        Err(RevolverError::InvalidExecutable { .. })
    ));

    // Removing the startup binary causes omitted/null preflight to fail too.
    fs::remove_file(main_dir.join("bin").join(bin_name))
        .expect("remove startup binary");
    assert!(matches!(
        rel_cfg.resolve_command_for_directory(&rel_cfg.cwd, false),
        Err(RevolverError::InvalidExecutable { .. })
    ));

    // Operator-supplied parent-traversing relative `<command>` resolving
    // outside the selected directory/root is permitted subject to executable
    // validation.
    let parent_cmd = format!("../shared/{bin_name}");
    let parent_cli = parse_cli_args([
        "mcp-revolver",
        "-C",
        &main_dir.to_string_lossy(),
        "--cd-constraint",
        &wt2_dir.to_string_lossy(),
        "--",
        &parent_cmd,
    ])
    .expect("parse");
    let parent_cfg = ProxyConfig::from_cli_with_context(
        parent_cli,
        tmp.path(),
        &BTreeMap::new(),
    )
    .expect("parent-traversing relative command config");
    let parent_in_wt2 = parent_cfg
        .resolve_command_for_directory(&wt2_dir, true)
        .expect("parent-traversing command resolves outside root");
    assert_eq!(parent_in_wt2, shared_dir.join(bin_name));

    // Absolute and bare PATH commands remain permanently startup-pinned.
    let abs_path = shared_dir.join(bin_name);
    let abs_cli = parse_cli_args([
        "mcp-revolver",
        "--allow-cd",
        "--",
        &abs_path.to_string_lossy(),
    ])
    .expect("parse");
    let abs_cfg = ProxyConfig::from_cli_with_context(
        abs_cli,
        tmp.path(),
        &BTreeMap::new(),
    )
    .expect("absolute command config");
    assert!(abs_cfg.relative_command.is_none());
    assert_eq!(
        abs_cfg
            .resolve_command_for_directory(&empty_dir, true)
            .expect("pinned"),
        abs_cfg.resolved_command
    );

    let bare_cli = parse_cli_args(["mcp-revolver", "--allow-cd", "--", "srv"])
        .expect("parse");
    let bare_cfg = ProxyConfig::from_cli_with_context(
        bare_cli,
        tmp.path(),
        &ambient_with_path(&shared_dir),
    )
    .expect("bare command config");
    assert!(bare_cfg.relative_command.is_none());
    assert_eq!(
        bare_cfg
            .resolve_command_for_directory(&empty_dir, true)
            .expect("pinned"),
        bare_cfg.resolved_command
    );
}

#[test]
fn validates_windows_cmd_safe_canonical_paths_and_ambiguous_relatives() {
    assert_eq!(
        validate_windows_cmd_safe_canonical_path(r"\\?\C:\work\wt2")
            .expect("normal local drive path"),
        r"C:\work\wt2"
    );
    assert_eq!(
        validate_windows_cmd_safe_canonical_path(r"\\?\D:\")
            .expect("drive root"),
        r"D:\"
    );
    assert_eq!(
        validate_windows_cmd_safe_canonical_path(r"\\?\c:\CONSOLE\COM10")
            .expect("non-reserved names"),
        r"c:\CONSOLE\COM10"
    );

    // Boundary length: 247 stripped chars allowed, 248 rejected.
    let ok_247 = format!(r"\\?\C:\{}", "a".repeat(244));
    assert_eq!(
        validate_windows_cmd_safe_canonical_path(&ok_247)
            .expect("247 chars ok")
            .len(),
        247
    );
    let too_long_248 = format!(r"\\?\C:\{}", "a".repeat(245));
    assert!(validate_windows_cmd_safe_canonical_path(&too_long_248).is_err());

    // Rejected forms: UNC, non-verbatim, forward slash, empty segment, `.` /
    // `..`, trailing space/dot, reserved DOS device names.
    for rejected in [
        r"\\?\UNC\server\share\dir",
        r"C:\work\wt2",
        r"\\?\C:\work/wt2",
        r"\\?\C:\work\",
        r"\\?\C:\work\\sub",
        r"\\?\C:\work\.\sub",
        r"\\?\C:\work\..\sub",
        r"\\?\C:\work\dir \sub",
        r"\\?\C:\work\dir.\sub",
        r"\\?\C:\work\CON",
        r"\\?\C:\work\nul.txt\sub",
        r"\\?\C:\work\COM1",
        r"\\?\C:\work\lpt9 .log",
    ] {
        assert!(
            validate_windows_cmd_safe_canonical_path(rejected).is_err(),
            "expected cmd.exe path validator to reject {rejected:?}"
        );
    }

    assert!(is_ambiguous_windows_relative_path("C:wt2"));
    assert!(is_ambiguous_windows_relative_path(r"\wt2"));
    assert!(is_ambiguous_windows_relative_path("/wt2"));
    assert!(!is_ambiguous_windows_relative_path(r"C:\wt2"));
    assert!(!is_ambiguous_windows_relative_path(r"\\?\C:\wt2"));
    assert!(!is_ambiguous_windows_relative_path(r"..\wt2"));
    assert!(!is_ambiguous_windows_relative_path("wt2"));
}
