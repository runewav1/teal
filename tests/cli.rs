use std::process::Command;

const TEAL: &str = env!("CARGO_BIN_EXE_teal");

fn offline_api(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(TEAL)
        .args(["+api", "--json"])
        .args(args)
        .env_remove("TEAL_PID")
        .env_remove("TEAL_PANE_TOKEN")
        .env_remove("TEAL_ENDPOINT")
        .env("TEAL_CONFIG", home.join("config.toml"))
        .env("TEAL_RUNTIME_DIR", home.join("run"))
        .env("TEAL_RESOURCES_DIR", home.join("resources"))
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .output()
        .unwrap()
}

fn local_json(home: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = offline_api(home, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn isolated_command(home: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut command = Command::new(TEAL);
    command
        .args(args)
        .env_remove("TEAL_PID")
        .env_remove("TEAL_PANE_TOKEN")
        .env_remove("TEAL_ENDPOINT")
        .env_remove("TEAL_DEBUG")
        .env("TEAL_CONFIG", home.join("config.toml"))
        .env("TEAL_RUNTIME_DIR", home.join("run"))
        .env("TEAL_RESOURCES_DIR", home.join("resources"))
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home);
    command
}

#[test]
fn invalid_command_line_input_fails_without_starting_the_gui() {
    let dir = tempfile::tempdir().unwrap();
    let output = isolated_command(dir.path(), &["."]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("teal: error: "), "{stderr}");
    assert!(stderr.contains("unexpected argument `.`"), "{stderr}");
    assert!(!stderr.contains("backdrop"), "{stderr}");

    let output = isolated_command(dir.path(), &["--font.size=invalid"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("teal: error: "), "{stderr}");
    assert!(stderr.contains("font.size"), "{stderr}");
    assert!(!stderr.contains("backdrop"), "{stderr}");

    let output = isolated_command(dir.path(), &["-e"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("requires a command")
    );
}

#[cfg(unix)]
#[test]
fn plain_launch_and_new_window_forward_the_invoking_pane() {
    use std::io::{Read, Write};
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    std::fs::DirBuilder::new().mode(0o700).create(&run).unwrap();
    let listener = UnixListener::bind(run.join("resident.sock")).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let expected = b"new-window\n42";
            let mut length = [0; 4];
            stream.read_exact(&mut length).unwrap();
            assert_eq!(u32::from_le_bytes(length) as usize, expected.len());
            let mut request = vec![0; expected.len()];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, expected);
            stream.write_all(&3u32.to_le_bytes()).unwrap();
            stream.write_all(b"ok\n").unwrap();
        }
    });
    for args in [&[][..], &["+new-window"]] {
        let output = isolated_command(dir.path(), args)
            .env("TEAL_PANE_TOKEN", "42")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    server.join().unwrap();
}

#[test]
fn debug_logging_is_opt_in_and_topics_are_filtered() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let args = ["+api", "--json", "call", "theme.list"];
    let normal = isolated_command(home, &args).output().unwrap();
    assert!(normal.status.success(), "{normal:?}");
    assert!(normal.stderr.is_empty());

    let debug = isolated_command(home, &args)
        .env("TEAL_DEBUG", "api")
        .output()
        .unwrap();
    assert!(debug.status.success(), "{debug:?}");
    let stderr = String::from_utf8(debug.stderr).unwrap();
    assert!(
        stderr.contains("teal: debug[api]: client request: call theme.list"),
        "{stderr}"
    );
    assert!(
        stderr.contains("teal: debug[api]: client reply: call theme.list"),
        "{stderr}"
    );

    let other_topic = isolated_command(home, &args)
        .env("TEAL_DEBUG", "config")
        .output()
        .unwrap();
    assert!(other_topic.status.success(), "{other_topic:?}");
    assert!(other_topic.stderr.is_empty());
}

#[test]
fn offline_settings_preserve_comments_and_reject_invalid_changes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let file = home.join("config.toml");
    std::fs::write(&file, "# font\r\n[font]\r\nsize = 12 # pt\r\n").unwrap();
    let call = |method, args| local_json(home, &["call", method, args]);
    assert_eq!(call("config.get", r#"{"key":"font.size"}"#), 12);
    assert_eq!(call("config.set", r#"{"key":"font.size","value":16}"#), 16);
    let saved = std::fs::read_to_string(&file).unwrap();
    assert_eq!(saved, "# font\r\n[font]\r\nsize = 16 # pt\r\n");
    for invalid in [
        r#"{"key":"font.size","value":"wrong"}"#,
        r#"{"key":"unknown","value":1}"#,
        r#"{"key":"appearance.theme","value":"missing"}"#,
    ] {
        assert!(
            !offline_api(home, &["call", "config.set", invalid])
                .status
                .success()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    }
    call("config.set", r#"{"key":"pane.float.opacity","value":0.5}"#);
    assert_eq!(call("config.get", r#"{"key":"pane.float.opacity"}"#), 0.5);
}

#[test]
fn offline_theme_list_shares_cli_sources_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let themes = home.join("resources").join("themes");
    let user = home
        .join(if cfg!(windows) { ".teal" } else { "teal" })
        .join("themes");
    let list = |args: &[&str]| local_json(home, args);
    assert_eq!(list(&["call", "theme.list"]), serde_json::json!([]));
    std::fs::create_dir_all(&themes).unwrap();
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(themes.join("Dusk"), "background = #000000\n").unwrap();
    std::fs::write(user.join("day"), "background = #ffffff\n").unwrap();
    let all = list(&["call", "theme.list"]);
    assert_eq!(
        all,
        serde_json::json!([
            {"name":"day","location":"user","path":user.join("day")},
            {"name":"Dusk","location":"resources","path":themes.join("Dusk")}
        ])
    );
    for (color, index) in [("dark", 1), ("light", 0)] {
        let args = serde_json::json!({"color":color}).to_string();
        let filtered = list(&["call", "theme.list", &args]);
        assert_eq!(filtered, serde_json::json!([all[index]]));
    }
    assert!(
        !offline_api(home, &["call", "theme.list", r#"{"color":"bad"}"#])
            .status
            .success()
    );
}

#[test]
fn offline_queries_and_discovery_do_not_fabricate_live_state() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let profiles = home
        .join(if cfg!(windows) { ".teal" } else { "teal" })
        .join("profiles");
    let query = |args: &[&str]| local_json(home, args);
    assert_eq!(query(&["call", "profile.list"]), serde_json::json!([]));
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join("python"),
        "name = Python shell\ncommand = python\n",
    )
    .unwrap();
    let list = query(&["call", "profile.list"]);
    assert_eq!(list[0]["id"], "python");
    assert_eq!(list[0]["name"], "Python shell");
    let entries = query(&["list"]);
    assert!(entries["profile.list"]["output_schema"].is_object());
    assert!(entries.get("action.submit").is_none());
    assert_eq!(
        query(&["describe", "profile.list"]),
        entries["profile.list"]
    );
    let version = query(&["call", "server.version"]);
    assert_eq!(query(&["app.version"]), env!("CARGO_PKG_VERSION"));
    assert_eq!(query(&["api", "app", "protocols"]), version);
    for args in [
        &["app.version", "owner.pid"][..],
        &["call", "pane.split", r#"{"profile":"python"}"#],
        &[
            "call",
            "action.submit",
            r#"{"action":"pane.split","profile":"python"}"#,
        ],
        &["--service", "call", "profile.list"],
        &["call", "profile.list", r#"{"extra":true}"#],
    ] {
        let output = offline_api(home, args);
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{args:?}"
        );
    }
}

fn stdout(args: &[&str]) -> String {
    let output = Command::new(TEAL)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    assert!(!output.stdout.contains(&0x1b));
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn version_json_is_plain_even_with_forced_color() {
    for version in ["+version", "--version"] {
        let output = Command::new(TEAL)
            .args([version, "--json"])
            .env_remove("NO_COLOR")
            .env("CLICOLOR_FORCE", "1")
            .output()
            .unwrap();
        assert!(output.status.success() && output.stderr.is_empty());
        assert!(output.stdout.ends_with(b"\n"));
        let build: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(build["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(build["os"], std::env::consts::OS);
    }
}

#[test]
fn grouped_commands_and_legacy_aliases_agree() {
    let root = stdout(&["-h"]);
    for (group, child, alias, option) in [
        ("+config", "get", "+explain-config", "font.size=14"),
        ("+config", "show", "+show-config", "--default"),
        ("+list", "keybinds", "+list-keybinds", "--default"),
        ("+list", "colors", "+list-colors", "--plain"),
    ] {
        assert!(root.contains(group) && !root.contains(alias));
        let output = stdout(&[group, child, option]);
        assert!(!output.is_empty());
        assert_eq!(output, stdout(&[alias, option]));
    }
    assert_eq!(
        stdout(&["+config", "show", "--all"]),
        stdout(&["+show-config", "--changes-only=false"])
    );
    assert_eq!(stdout(&["+config"]), stdout(&["+config", "-h"]));
    assert!(stdout(&["+list", "themes", "-h"]).contains("--color"));
    assert!(stdout(&["+config", "edit", "-h"]).contains("Usage: teal +config edit"));
}

#[test]
fn separate_option_values_match_inline_values() {
    assert_eq!(
        stdout(&["+config", "get", "--option", "font.size=14"]),
        stdout(&["+config", "get", "--option=font.size=14"]),
    );
    let dir = tempfile::tempdir().unwrap();
    let themes = dir.path().join("themes");
    std::fs::create_dir(&themes).unwrap();
    std::fs::write(themes.join("test-dark"), "background = #000000\n").unwrap();
    let list = |args: &[&str]| {
        let result = Command::new(TEAL)
            .env("TEAL_RESOURCES_DIR", dir.path())
            .args(["+list", "themes", "--path"])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let dark = list(&["--color", "dark"]);
    assert!(dark.contains("test-dark"));
    assert_eq!(dark, list(&["--color=dark"]));
}

#[test]
fn argument_errors_name_the_problem_before_dispatch() {
    for (args, detail) in [
        (&["+unknown"][..], "unknown command `+unknown`"),
        (&["+profiles"], "unknown command `+profiles`"),
        (
            &["+ssh", "home", "--auth", "--list"],
            "--auth requires a value",
        ),
        (
            &["+ssh", "--list", "home", "--stop"],
            "cannot combine --list and --stop",
        ),
        (
            &["+ssh", "home", "--kill"],
            "--kill requires a session name",
        ),
        (
            &["+list", "fonts", "--family", "--bold"],
            "--family requires a value",
        ),
        (
            &["+api", "--pid", "0"],
            "--pid requires a positive process ID",
        ),
        (&["+api", "--target", "123", "--self"], "--target or --self"),
        (
            &["+quit", "--pid", "abc"],
            "--pid requires a positive process ID",
        ),
    ] {
        let result = Command::new(TEAL).args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?}");
        assert!(result.stdout.is_empty());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.contains(detail), "{args:?}: {error}");
    }
}

#[test]
fn validate_accepts_a_path_and_reports_errors_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample config");
    let validate = || {
        Command::new(TEAL)
            .args(["+config", "validate"])
            .arg(&path)
            .output()
            .unwrap()
    };
    std::fs::write(&path, "[font]\nsize = 14\n").unwrap();
    let valid = validate();
    assert!(valid.status.success(), "{valid:?}");
    assert!(valid.stdout.is_empty() && valid.stderr.is_empty());
    std::fs::write(&path, "[font]\nsize = 'invalid'\n").unwrap();
    let invalid = validate();
    assert_eq!(invalid.status.code(), Some(1));
    assert!(invalid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("font.size"));
}

#[test]
fn redirected_cli_text_is_complete_and_line_terminated() {
    for args in [
        &["+help"][..],
        &["+version"],
        &["+ssh", "--help"],
        &["+ssh", "--devices", "--help"],
        &["+ssh", "--devices", "keys", "create", "--help"],
        &["+show-config", "--default"],
    ] {
        let output = Command::new(TEAL)
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.ends_with(b"\n"), "{args:?}");
        assert!(!output.stdout.contains(&b'\r'), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn remote_help_keeps_device_commands_under_ssh() {
    let help = stdout;
    assert!(!help(&["-h"]).contains("+device"));
    let ssh = help(&["+ssh", "-h"]);
    assert_eq!(ssh, help(&["+ssh"]));
    assert!(ssh.contains("--devices --help"));
    let devices = help(&["+ssh", "--devices", "--help"]);
    assert_eq!(devices, help(&["+ssh", "--devices", "-h"]));
    assert!(devices.contains("revoke <id>"));
    assert!(devices.contains("keys create <name>"));
    assert!(devices.contains("On the client:"));
    assert!(devices.contains("reset <id|host>"));
    assert!(devices.contains("--offline"));
    assert!(!devices.contains("viewer"));
    assert!(!devices.contains("delete-key"));
    assert!(!devices.contains("  create <name>"));
    assert!(!ssh.contains("revoke"));
    let create = help(&["+ssh", "--devices", "keys", "create", "-h"]);
    assert!(create.contains("--init-parent"));
    assert!(create.contains("--parent <hex>"));
    assert!(!create.contains("<handle-hex>"));
    assert!(!devices.contains("--init-parent"));
}

#[test]
fn device_commands_explain_missing_arguments() {
    let home = tempfile::tempdir().unwrap();
    for command in [
        "show",
        "connect",
        "logout",
        "forget",
        "reset",
        "check",
        "suspend",
        "resume",
        "revoke",
        "keys show",
        "keys create",
        "keys delete",
    ] {
        let output = isolated_command(home.path(), &["+ssh", "--devices"])
            .args(command.split_whitespace())
            .output()
            .unwrap();
        let message = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(
            message.contains(&format!("usage: teal +ssh --devices {command} ")),
            "{message}"
        );
        assert!(message.contains('<'), "{message}");
    }
}

#[test]
fn saved_hosts_can_be_listed_and_forgotten_without_tpm_or_service() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = isolated_command(home.path(), &["+ssh", "--devices"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run(&["--offline", "--json"]).trim(), "[]");
    let dir = home
        .path()
        .join(if cfg!(windows) { ".teal" } else { "teal" })
        .join("remote/devices");
    let id = "a1b2c3d4000000000000000000000000";
    let key = sshake::Identity::generate().unwrap();
    let host = sshake::Identity::generate().unwrap();
    let record = serde_json::json!({
        "state":"enrolled", "name":"mango", "key":"mango", "id":id,
        "account":"alice", "user":"alice", "hostname":"mango", "alias":"mango",
        "address":"127.0.0.1:4443", "certificate":key.peer().as_der(), "server":host.peer().as_der()
    });
    let file = dir.join("profile-mango.json");
    let mut invalid = record.clone();
    invalid["key"] = "host".into();
    std::fs::write(&file, invalid.to_string()).unwrap();
    let rejected = isolated_command(home.path(), &["+ssh", "--devices", "forget", "mango"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), invalid.to_string());
    std::fs::write(&file, record.to_string()).unwrap();
    let table = run(&["--offline", "--hosts"]);
    assert!(
        table.contains("a1b2c3d4  host    unknown     alice@mango"),
        "{table}"
    );
    let json = run(&["list", "--hosts", "--offline", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(rows[0]["id"], id);
    assert_eq!(rows[0]["type"], "host");
    assert_eq!(
        rows[0]["key"],
        data_encoding::HEXLOWER.encode(&key.peer().key_fingerprint().unwrap())
    );
    assert!(rows[0].get("certificate").is_none());
    run(&["forget", "alice@mango"]);
    assert!(!file.exists());
    let mut rotated = record;
    let replacement = format!("mango.{}", "ab".repeat(16));
    rotated["key"] = replacement.clone().into();
    std::fs::write(&file, rotated.to_string()).unwrap();
    run(&["forget", "A1B2"]);
    assert_eq!(run(&["--offline", "--hosts", "--json"]).trim(), "[]");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"state":"unused","key":replacement})
    );
}

#[test]
fn device_alias_is_rejected() {
    for args in [
        &["+device"][..],
        &["+device", "--help"],
        &["+device", "-h"],
        &["+device", "connect", "home"],
    ] {
        let output = Command::new(TEAL).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("unknown command `+device`"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn device_help_covers_every_subcommand() {
    for (args, expected) in [
        (&["+ssh", "--devices", "list", "-h"][..], "--offline"),
        (&["+ssh", "--devices", "show", "-h"], "--json"),
        (&["+ssh", "--devices", "host", "-h"], "[ADDRESS|DEFAULT]..."),
        (
            &["+ssh", "--devices", "serve", "-h"],
            "[ADDRESS|DEFAULT]...",
        ),
        (&["+ssh", "--devices", "stop", "-h"], "Stop the local"),
        (
            &["+ssh", "--devices", "check", "host", "-h"],
            "local listener",
        ),
        (
            &["+ssh", "--devices", "check", "laptop", "-h"],
            "without opening a shell",
        ),
        (&["+ssh", "--devices", "suspend", "-h"], "suspend <id>"),
        (&["+ssh", "--devices", "resume", "-h"], "resume <id>"),
        (&["+ssh", "--devices", "revoke", "-h"], "revoke <id>"),
        (
            &["+ssh", "--devices", "connect", "-h"],
            "connect <id|host> [--id <name>]",
        ),
        (&["+ssh", "--devices", "logout", "-h"], "logout <id|host>"),
        (
            &["+ssh", "--devices", "forget", "-h"],
            "forget <id|host> [--delete-key --confirm]",
        ),
        (
            &["+ssh", "--devices", "reset", "-h"],
            "reset <id|host> [--confirm]",
        ),
        (
            &["+ssh", "--devices", "keys", "-h"],
            "Manage local TPM keys",
        ),
        (
            &["+ssh", "--devices", "keys", "list", "-h"],
            "keys [list] [--json]",
        ),
        (
            &["+ssh", "--devices", "keys", "show", "-h"],
            "keys show <id> [--json]",
        ),
        (
            &["+ssh", "--devices", "keys", "create", "-h"],
            "keys create <name> --parent <hex>",
        ),
        (
            &["+ssh", "--devices", "keys", "delete", "-h"],
            "keys delete <id> --confirm",
        ),
    ] {
        let text = stdout(args);
        assert!(
            text.contains("Usage: teal +ssh --devices"),
            "{args:?}: {text}"
        );
        assert!(text.contains(expected), "{args:?}: {text}");
    }
}

#[test]
fn errors_finish_on_stderr_and_set_the_exit_code() {
    for args in [
        &["+missing"][..],
        &["+show-config", "--missing"],
        &["+config", "missing"],
        &["+config", "edit", "unexpected"],
        &["+config", "get"],
        &["+list", "missing"],
        &["+list", "themes", "--color=invalid"],
        &["+ssh", "home", "--auth=invalid"],
        &["+ssh", "--devices", "revoke"],
    ] {
        let output = Command::new(TEAL).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(output.stderr.starts_with(b"teal: "));
        assert!(output.stderr.ends_with(b"\n"));
    }
}

#[cfg(windows)]
#[test]
fn windows_shells_can_wait_for_teal() {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(TEAL).unwrap();
    let mut offset = [0; 4];
    file.seek(SeekFrom::Start(0x3c)).unwrap();
    file.read_exact(&mut offset).unwrap();
    // PE signature + COFF header + Subsystem offset in the optional header.
    file.seek(SeekFrom::Start(
        u64::from(u32::from_le_bytes(offset)) + 24 + 68,
    ))
    .unwrap();
    let mut subsystem = [0; 2];
    file.read_exact(&mut subsystem).unwrap();
    assert_eq!(u16::from_le_bytes(subsystem), 3, "expected Windows CUI");
}
