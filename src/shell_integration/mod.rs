//! Automatic shell-integration injection at PTY spawn.
//!
//! Uses Ghostty's shell startup mechanisms and Teal's OSC 7/133 hooks.

mod scripts;

use std::ffi::{OsStr, OsString};
#[cfg(any(windows, test))]
use std::path::Path;
use std::path::PathBuf;

use crate::config::Config;
use crate::config::app::{ShellIntegration, ShellIntegrationFeatures};
use crate::pty::CommandBuilder;

/// Shells Teal can inject integration for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Elvish,
    Fish,
    Nushell,
    Zsh,
    /// Windows PowerShell / pwsh (Teal extension; Ghostty has no pwsh).
    Pwsh,
}

/// Build the platform default interactive shell.
///
/// On Windows, prefers `pwsh` then Windows PowerShell 5.1 so shell
/// integration and OSC 7 cwd inheritance work out of the box. `%ComSpec%`
/// (`cmd.exe`) is only the last resort. On Unix this is portable-pty's
/// `$SHELL` / password-database default.
pub fn default_command_builder() -> CommandBuilder {
    #[cfg(windows)]
    if let Some(exe) = windows_default_shell() {
        return CommandBuilder::new(exe);
    }
    CommandBuilder::new_default_prog()
}

/// Apply shell-integration env and argv wrapping to `builder`.
///
/// Always sets `GHOSTTY_SHELL_FEATURES` / `TEAL_SHELL_FEATURES` when any
/// feature is enabled (Ghostty sets features even for `shell-integration =
/// none`). Injection is skipped when the mode is `none` or the shell cannot
/// be detected / wrapped.
pub fn apply(builder: &mut CommandBuilder, config: &Config) {
    let features = config.app.shell_integration_features;
    let cursor_blink = config.cursor.blink.unwrap_or(true);
    if let Some(value) = features_env_value(&features, cursor_blink) {
        builder.env("GHOSTTY_SHELL_FEATURES", &value);
        builder.env("TEAL_SHELL_FEATURES", &value);
    } else {
        builder.env_remove("GHOSTTY_SHELL_FEATURES");
        builder.env_remove("TEAL_SHELL_FEATURES");
    }
    builder.env("TEAL_SHELL_INTEGRATION", "1");

    if config.app.shell_integration == ShellIntegration::None {
        return;
    }

    // `teal +api` also works from shells without an injection script (e.g. sh).
    if features.path {
        add_bin_to_path(builder);
    }

    let Some(shell) = resolve_shell(config.app.shell_integration, builder) else {
        return;
    };

    match shell {
        Shell::Pwsh => inject_pwsh(builder),
        Shell::Bash => inject_bash(builder),
        Shell::Fish | Shell::Elvish => inject_xdg(builder),
        Shell::Nushell => inject_nushell(builder, features.sudo),
        Shell::Zsh => inject_zsh(builder),
    }
}

fn add_bin_to_path(builder: &mut CommandBuilder) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let (Some(bin), Some(path)) = (exe.parent(), builder.get_env("PATH")) else {
        return;
    };
    let mut paths: Vec<_> = std::env::split_paths(path).collect();
    if !paths.iter().any(|path| path == bin) {
        paths.push(bin.to_owned());
        if let Ok(path) = std::env::join_paths(paths) {
            builder.env("PATH", path);
        }
    }
}

/// Encode features the way Ghostty's scripts expect (`cursor:blink,path,…`).
pub fn features_env_value(
    features: &ShellIntegrationFeatures,
    cursor_blink: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if features.cursor {
        parts.push(if cursor_blink {
            "cursor:blink".to_owned()
        } else {
            "cursor:steady".to_owned()
        });
    }
    if features.path {
        parts.push("path".to_owned());
    }
    if features.ssh_env {
        parts.push("ssh-env".to_owned());
    }
    if features.ssh_terminfo {
        parts.push("ssh-terminfo".to_owned());
    }
    if features.sudo {
        parts.push("sudo".to_owned());
    }
    if features.title {
        parts.push("title".to_owned());
    }
    // Ghostty sorts alphabetically; cursor already leads when present because
    // of the `:blink`/`:steady` suffix sort order among these names.
    parts.sort();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

fn resolve_shell(mode: ShellIntegration, builder: &CommandBuilder) -> Option<Shell> {
    match mode {
        ShellIntegration::None => None,
        ShellIntegration::Bash => Some(Shell::Bash),
        ShellIntegration::Elvish => Some(Shell::Elvish),
        ShellIntegration::Fish => Some(Shell::Fish),
        ShellIntegration::Nushell => Some(Shell::Nushell),
        ShellIntegration::Zsh => Some(Shell::Zsh),
        ShellIntegration::Detect => detect_shell(builder),
    }
}

fn detect_shell(builder: &CommandBuilder) -> Option<Shell> {
    let exe = if builder.is_default_prog() {
        // portable-pty empty argv → ComSpec / $SHELL. Teal's
        // [`default_command_builder`] usually supplies a real argv instead.
        PathBuf::from(builder.get_shell())
    } else {
        builder.get_argv().first()?.into()
    };
    detect_shell_basename(exe.file_stem()?.to_str()?)
}

/// Resolve `pwsh.exe` then `powershell.exe` from PATH and common install
/// locations. Returns `None` only when neither exists (rare).
#[cfg(windows)]
pub(crate) fn windows_default_shell() -> Option<PathBuf> {
    for name in ["pwsh.exe", "powershell.exe"] {
        if let Some(path) = find_on_path(name) {
            return Some(path);
        }
    }
    windows_known_shell_paths()
        .into_iter()
        .find(|candidate| executable_exists(candidate))
}

#[cfg(windows)]
fn windows_known_shell_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local_app = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from);

    if let Some(root) = &program_files {
        out.extend(versioned_pwsh(root.join("PowerShell")));
        out.push(root.join("PowerShell").join("7").join("pwsh.exe"));
    }
    if let Some(root) = &program_files_x86 {
        out.extend(versioned_pwsh(root.join("PowerShell")));
    }
    if let Some(local) = &local_app {
        out.extend(versioned_pwsh(local.join("Microsoft").join("WindowsApps")));
        // Store / user install layouts.
        out.push(local.join("Microsoft").join("WindowsApps").join("pwsh.exe"));
    }
    if let Some(root) = system_root {
        out.push(
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        );
    }
    out
}

#[cfg(windows)]
fn versioned_pwsh(root: PathBuf) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut versions = Vec::new();
    for entry in entries.flatten() {
        let exe = entry.path().join("pwsh.exe");
        if executable_exists(&exe) {
            let major = entry
                .file_name()
                .to_string_lossy()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
                .unwrap_or(0);
            versions.push((std::cmp::Reverse(major), exe));
        }
    }
    versions.sort_by_key(|a| a.0);
    versions.into_iter().map(|(_, path)| path).collect()
}

#[cfg(windows)]
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if executable_exists(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
fn executable_exists(path: &Path) -> bool {
    path.is_file()
        || std::fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.file_type().is_file() || meta.file_type().is_symlink())
}

/// Detect from an executable basename (no directory, optional `.exe`).
pub fn detect_shell_basename(name: &str) -> Option<Shell> {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let name = name.strip_prefix('-').unwrap_or(name); // login shells: -bash
    match name {
        "bash" => Some(Shell::Bash),
        "elvish" => Some(Shell::Elvish),
        "fish" => Some(Shell::Fish),
        "nu" | "nushell" => Some(Shell::Nushell),
        "zsh" => Some(Shell::Zsh),
        "pwsh" | "pwsh-preview" | "powershell" => Some(Shell::Pwsh),
        _ => None,
    }
}

fn inject_xdg(builder: &mut CommandBuilder) {
    let Some(dir) = scripts::cache_dir() else {
        return;
    };
    let mut paths = vec![dir.clone()];
    match builder.get_env("XDG_DATA_DIRS") {
        Some(value) if !value.is_empty() => paths.extend(std::env::split_paths(value)),
        None if cfg!(unix) => paths.extend([
            PathBuf::from("/usr/local/share"),
            PathBuf::from("/usr/share"),
        ]),
        _ => {}
    }
    let Ok(value) = std::env::join_paths(paths) else {
        return;
    };
    builder.env("TEAL_SHELL_XDG_DIR", dir);
    builder.env("XDG_DATA_DIRS", value);
}

fn inject_zsh(builder: &mut CommandBuilder) {
    if argv_has_option(builder.get_argv(), &["--command"], b"c") {
        return;
    }
    let Some(dir) = scripts::cache_dir() else {
        return;
    };
    if let Some(original) = builder.get_env("ZDOTDIR").map(OsStr::to_owned) {
        builder.env("TEAL_ZSH_ORIGINAL_ZDOTDIR", original);
    } else {
        builder.env_remove("TEAL_ZSH_ORIGINAL_ZDOTDIR");
    }
    builder.env("ZDOTDIR", dir.join("zsh"));
}

fn inject_nushell(builder: &mut CommandBuilder, sudo: bool) {
    // Modern Nu already reports cwd and prompt marks, including on Windows.
    // A CLI command, script or custom --execute should keep its original scope.
    if (cfg!(windows) && builder.is_default_prog())
        || !sudo
        || builder.get_env("TERMINFO").is_none_or(OsStr::is_empty)
        || !builder.get_argv().iter().skip(1).all(|arg| {
            matches!(
                arg.to_str(),
                Some("-i" | "--interactive" | "-l" | "--login" | "--no-config-file")
            )
        })
    {
        return;
    }
    let Some(dir) = scripts::cache_dir() else {
        return;
    };
    let path = dir.join("teal.nu");
    let Some(path) = path.to_str() else {
        return;
    };
    // Nu raw strings use a variable number of hashes as the delimiter.
    let mut delimiter = String::from("#");
    while path.contains(&format!("'{delimiter}")) {
        delimiter.push('#');
    }
    let command = format!("use r{delimiter}'{path}'{delimiter} *");
    materialize_login_shell(builder);
    builder.arg("--execute");
    builder.arg(command);
}

fn materialize_login_shell(builder: &mut CommandBuilder) {
    if builder.is_default_prog() {
        let shell = builder.get_shell();
        builder.get_argv_mut().extend([shell.into(), "-l".into()]);
    }
}

fn argv_has_option(argv: &[OsString], long: &[&str], short: &[u8]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| *arg != "--" && *arg != "-")
        .any(|arg| {
            let Some(arg) = arg.to_str() else {
                return false;
            };
            if let Some(option) = arg.strip_prefix("--") {
                let name = option.split('=').next().unwrap_or_default();
                return long
                    .iter()
                    .any(|flag| flag.strip_prefix("--") == Some(name));
            }
            arg.strip_prefix('-')
                .is_some_and(|flags| flags.as_bytes().iter().any(|byte| short.contains(byte)))
        })
}

fn inject_pwsh(builder: &mut CommandBuilder) {
    if builder.is_default_prog() {
        // Empty argv means portable-pty's ComSpec path; leave cmd alone.
        return;
    }
    let argv = builder.get_argv();
    if argv_has_pwsh_script_flag(argv) {
        return;
    }
    let Some(dir) = scripts::cache_dir() else {
        return;
    };
    let script = dir.join("teal.ps1");
    let path = script.to_string_lossy().replace('\'', "''");
    let command = format!(". '{path}'");
    let mut next = Vec::with_capacity(argv.len() + 3);
    next.push(argv[0].clone());
    for arg in argv.iter().skip(1) {
        next.push(arg.clone());
    }
    if !argv_has_flag(argv, "-NoLogo") {
        next.push(OsStr::new("-NoLogo").into());
    }
    if !argv_has_flag(argv, "-NoExit") {
        next.push(OsStr::new("-NoExit").into());
    }
    next.push(OsStr::new("-Command").into());
    next.push(command.into());
    *builder.get_argv_mut() = next;
}

fn inject_bash(builder: &mut CommandBuilder) {
    if (cfg!(windows) && builder.is_default_prog())
        || argv_has_option(builder.get_argv(), &["--command", "--posix"], b"c")
    {
        return;
    }

    #[cfg(target_os = "macos")]
    {
        // The system Bash 3.2 does not load ENV far enough into startup to
        // undo our temporary POSIX mode. Leave it usable for manual sourcing.
        let system_bash = if builder.is_default_prog() {
            builder.get_shell() == "/bin/bash"
        } else {
            builder.get_argv()[0] == "/bin/bash"
        };
        if system_bash {
            return;
        }
    }

    let Some(dir) = scripts::cache_dir() else {
        return;
    };
    let script = dir.join("ghostty.bash");
    materialize_login_shell(builder);
    let argv = builder.get_argv();

    let mut inject_flags = String::from("1");
    let mut rcfile: Option<OsString> = None;
    let mut next = Vec::new();
    next.push(argv[0].clone());
    next.push(OsStr::new("--posix").into());

    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].to_string_lossy();
        if arg == "--norc" {
            inject_flags.push_str(" --norc");
        } else if arg == "--noprofile" {
            inject_flags.push_str(" --noprofile");
        } else if arg == "--rcfile" || arg == "--init-file" {
            i += 1;
            if i < argv.len() {
                rcfile = Some(argv[i].clone());
            }
        } else if arg == "-" || arg == "--" {
            next.push(argv[i].clone());
            i += 1;
            while i < argv.len() {
                next.push(argv[i].clone());
                i += 1;
            }
            break;
        } else {
            next.push(argv[i].clone());
        }
        i += 1;
    }

    if let Some(existing) = builder.get_env("ENV").map(OsStr::to_owned) {
        builder.env("GHOSTTY_BASH_ENV", existing);
    }
    builder.env("ENV", script.as_os_str());
    builder.env("GHOSTTY_BASH_INJECT", &inject_flags);
    if let Some(rcfile) = rcfile {
        builder.env("GHOSTTY_BASH_RCFILE", rcfile);
    }
    if builder.get_env("HISTFILE").is_none()
        && let Some(home) = builder.get_env("HOME")
    {
        let history = PathBuf::from(home).join(".bash_history");
        builder.env("HISTFILE", history);
        builder.env("GHOSTTY_BASH_UNEXPORT_HISTFILE", "1");
    }
    *builder.get_argv_mut() = next;
}

fn argv_has_flag(argv: &[std::ffi::OsString], flag: &str) -> bool {
    argv.iter()
        .skip(1)
        .any(|arg| arg.eq_ignore_ascii_case(flag))
}

fn argv_has_pwsh_script_flag(argv: &[std::ffi::OsString]) -> bool {
    const FLAGS: &[&str] = &[
        "-Command",
        "-c",
        "-CommandWithArgs",
        "-cwa",
        "-File",
        "-f",
        "-EncodedCommand",
        "-enc",
        "-ec",
        "-e",
        "-NonInteractive",
        "-noni",
    ];
    argv.iter()
        .skip(1)
        .any(|arg| FLAGS.iter().any(|flag| arg.eq_ignore_ascii_case(flag)))
}

/// The content-addressed directory holding the extracted shell scripts.
pub fn script_cache_dir() -> Option<PathBuf> {
    scripts::cache_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::ShellIntegrationFeatures;

    #[test]
    fn path_feature_works_without_a_shell_wrapper() {
        let mut config = Config::default();
        let exe = std::env::current_exe().unwrap();
        for enabled in [true, false] {
            config.app.shell_integration_features.path = enabled;
            let mut builder = CommandBuilder::new("sh");
            builder.env("PATH", "bin");
            apply(&mut builder, &config);
            let mut paths = std::env::split_paths(builder.get_env("PATH").unwrap());
            assert_eq!(paths.next(), Some(PathBuf::from("bin")));
            assert_eq!(
                paths.next(),
                enabled.then(|| exe.parent().unwrap().to_owned())
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_default_prefers_powershell_family() {
        let builder = default_command_builder();
        assert!(
            !builder.is_default_prog(),
            "should not fall back to empty ComSpec argv"
        );
        let exe = builder.get_argv()[0].to_string_lossy().to_lowercase();
        assert!(
            exe.contains("pwsh") || exe.contains("powershell"),
            "expected pwsh/powershell, got {exe}"
        );
    }

    #[test]
    fn detects_common_shell_basenames() {
        assert_eq!(detect_shell_basename("bash"), Some(Shell::Bash));
        assert_eq!(detect_shell_basename("bash.exe"), Some(Shell::Bash));
        assert_eq!(detect_shell_basename("-bash"), Some(Shell::Bash));
        assert_eq!(detect_shell_basename("pwsh"), Some(Shell::Pwsh));
        assert_eq!(detect_shell_basename("powershell.exe"), Some(Shell::Pwsh));
        assert_eq!(detect_shell_basename("nu"), Some(Shell::Nushell));
        assert_eq!(detect_shell_basename("cmd"), None);
        assert_eq!(detect_shell_basename("cmd.exe"), None);
    }

    #[test]
    fn encodes_features_like_ghostty() {
        let all = ShellIntegrationFeatures {
            cursor: true,
            sudo: true,
            title: true,
            ssh_env: true,
            ssh_terminfo: true,
            path: true,
        };
        assert_eq!(
            features_env_value(&all, true).as_deref(),
            Some("cursor:blink,path,ssh-env,ssh-terminfo,sudo,title")
        );
        assert_eq!(
            features_env_value(&all, false).as_deref(),
            Some("cursor:steady,path,ssh-env,ssh-terminfo,sudo,title")
        );
        assert_eq!(
            features_env_value(
                &ShellIntegrationFeatures {
                    cursor: false,
                    sudo: true,
                    title: false,
                    ssh_env: true,
                    ssh_terminfo: false,
                    path: false,
                },
                true
            )
            .as_deref(),
            Some("ssh-env,sudo")
        );
        assert!(
            features_env_value(
                &ShellIntegrationFeatures {
                    cursor: false,
                    sudo: false,
                    title: false,
                    ssh_env: false,
                    ssh_terminfo: false,
                    path: false,
                },
                true
            )
            .is_none()
        );
    }

    #[test]
    fn unix_cursor_integration_restores_the_configured_default() {
        for script in [
            include_str!("scripts/zsh/teal.zsh"),
            include_str!("scripts/ghostty.bash"),
            include_str!("scripts/fish/vendor_conf.d/teal.fish"),
            include_str!("scripts/elvish/lib/teal-integration.elv"),
        ] {
            assert!(script.contains("\\e[0 q"), "{script}");
            assert!(!script.contains("\\e[5 q"), "{script}");
            assert!(!script.contains("\\e[6 q"), "{script}");
        }
    }

    #[test]
    fn injects_pwsh_command_dot_source() {
        let mut config = Config::default();
        config.app.shell_integration = ShellIntegration::Detect;
        let mut builder = CommandBuilder::new("pwsh");
        builder.arg("-NoLogo");
        apply(&mut builder, &config);
        let argv: Vec<_> = builder
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv[0], "pwsh");
        assert!(argv.iter().any(|a| a.eq_ignore_ascii_case("-NoExit")));
        let command = argv.iter().position(|a| a.eq_ignore_ascii_case("-Command"));
        let command = command.expect("-Command");
        assert!(argv[command + 1].contains("teal.ps1"));
        assert_eq!(
            builder
                .get_env("TEAL_SHELL_INTEGRATION")
                .and_then(|v| v.to_str()),
            Some("1")
        );
        assert!(builder.get_env("GHOSTTY_SHELL_FEATURES").is_some());
    }

    #[test]
    fn skips_pwsh_when_command_already_set() {
        let mut config = Config::default();
        config.app.shell_integration = ShellIntegration::Detect;
        let mut builder = CommandBuilder::new("pwsh");
        builder.args(["-Command", "Get-Date"]);
        apply(&mut builder, &config);
        let argv: Vec<_> = builder
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, ["pwsh", "-Command", "Get-Date"]);
    }

    #[test]
    fn injects_bash_posix_and_env() {
        let mut config = Config::default();
        config.app.shell_integration = ShellIntegration::Bash;
        let mut builder = CommandBuilder::new("bash");
        builder.arg("-l");
        apply(&mut builder, &config);
        let argv: Vec<_> = builder
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv[0], "bash");
        assert_eq!(argv[1], "--posix");
        assert!(argv.iter().any(|a| a == "-l"));
        let env = builder
            .get_env("ENV")
            .expect("ENV")
            .to_string_lossy()
            .into_owned();
        assert!(env.contains("ghostty.bash"), "{env}");
        assert_eq!(
            builder
                .get_env("GHOSTTY_BASH_INJECT")
                .and_then(|v| v.to_str()),
            Some("1")
        );
    }

    #[test]
    fn prepares_zsh_startup_without_losing_user_zdotdir() {
        let mut builder = CommandBuilder::new("zsh");
        builder.args(["-l", "-i"]);
        builder.env("ZDOTDIR", "user-zsh-config");
        apply(&mut builder, &Config::default());
        assert_eq!(builder.get_argv(), &["zsh", "-l", "-i"]);
        assert_eq!(
            builder.get_env("TEAL_ZSH_ORIGINAL_ZDOTDIR"),
            Some(OsStr::new("user-zsh-config"))
        );
        let dir = Path::new(builder.get_env("ZDOTDIR").unwrap());
        assert!(dir.join(".zshenv").is_file());
    }

    #[test]
    fn adds_fish_and_elvish_resources_without_replacing_data_dirs() {
        for shell in ["fish", "elvish"] {
            let mut builder = CommandBuilder::new(shell);
            builder.env("XDG_DATA_DIRS", "user-data");
            apply(&mut builder, &Config::default());
            let dirs: Vec<_> =
                std::env::split_paths(builder.get_env("XDG_DATA_DIRS").unwrap()).collect();
            assert_eq!(dirs.len(), 2);
            assert_eq!(dirs[1], Path::new("user-data"));
            assert_eq!(
                builder.get_env("TEAL_SHELL_XDG_DIR"),
                Some(dirs[0].as_os_str())
            );
            assert!(dirs[0].join(shell).is_dir());
        }
    }

    #[test]
    fn preserves_nushell_commands() {
        let mut config = Config::default();
        config.app.shell_integration_features.sudo = true;
        let mut builder = CommandBuilder::new("nu");
        builder.env("TERMINFO", "custom-terminfo");
        apply(&mut builder, &config);
        assert_eq!(builder.get_argv()[1], "--execute");
        assert!(builder.get_argv()[2].to_string_lossy().contains("teal.nu"));

        let mut builder = CommandBuilder::new("nu");
        builder.env("TERMINFO", "custom-terminfo");
        builder.args(["-c", "pwd"]);
        apply(&mut builder, &config);
        assert_eq!(builder.get_argv(), &["nu", "-c", "pwd"]);
    }

    #[test]
    fn none_skips_argv_wrap_but_sets_features() {
        let mut config = Config::default();
        config.app.shell_integration = ShellIntegration::None;
        let mut builder = CommandBuilder::new("pwsh");
        apply(&mut builder, &config);
        assert_eq!(
            builder
                .get_argv()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["pwsh"]
        );
        assert!(builder.get_env("GHOSTTY_SHELL_FEATURES").is_some());
    }
}
