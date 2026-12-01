//! Automatic shell-integration injection at PTY spawn.
//!
//! Ports Ghostty's `termio/shell_integration.zig` detect/inject flow for
//! bash (ENV + `--posix`) and adds a Windows PowerShell path (Partty-shaped
//! OSC 7 / OSC 133) so default ConPTY shells report cwd for
//! `*-inherit-working-directory`.
//!
//! Ghostty bash scripts keep their `GHOSTTY_*` env names. Mina also sets
//! `MINA_SHELL_FEATURES` / `MINA_SHELL_INTEGRATION` for branding and the
//! PowerShell script.

mod scripts;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::config::app::{ShellIntegration, ShellIntegrationFeatures};
use crate::config::Config;
use crate::pty::CommandBuilder;

use scripts::ScriptKind;

/// Shells Mina can inject integration for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Elvish,
    Fish,
    Nushell,
    Zsh,
    /// Windows PowerShell / pwsh (Mina extension; Ghostty has no pwsh).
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
/// Always sets `GHOSTTY_SHELL_FEATURES` / `MINA_SHELL_FEATURES` when any
/// feature is enabled (Ghostty sets features even for `shell-integration =
/// none`). Injection is skipped when the mode is `none` or the shell cannot
/// be detected / wrapped.
pub fn apply(builder: &mut CommandBuilder, config: &Config) {
    let features = config.app.shell_integration_features;
    let cursor_blink = config.cursor.blink.unwrap_or(true);
    if let Some(value) = features_env_value(&features, cursor_blink) {
        builder.env("GHOSTTY_SHELL_FEATURES", &value);
        builder.env("MINA_SHELL_FEATURES", &value);
    }
    builder.env("MINA_SHELL_INTEGRATION", "1");

    if config.app.shell_integration == ShellIntegration::None {
        return;
    }

    let shell = match resolve_shell(config.app.shell_integration, builder) {
        Some(shell) => shell,
        None => return,
    };

    match shell {
        Shell::Pwsh => inject_pwsh(builder),
        Shell::Bash => inject_bash(builder),
        // Fish / elvish / nushell / zsh need a resource tree (XDG / ZDOTDIR).
        // Scripts are not vendored yet; detect still succeeds for features.
        Shell::Fish | Shell::Elvish | Shell::Nushell | Shell::Zsh => {}
    }
}

/// Encode features the way Ghostty's scripts expect (`cursor:blink,path,…`).
pub fn features_env_value(features: &ShellIntegrationFeatures, cursor_blink: bool) -> Option<String> {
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
        // portable-pty empty argv → ComSpec / $SHELL. Mina's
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
fn windows_default_shell() -> Option<PathBuf> {
    for name in ["pwsh.exe", "powershell.exe"] {
        if let Some(path) = find_on_path(name) {
            return Some(path);
        }
    }
    for candidate in windows_known_shell_paths() {
        if executable_exists(&candidate) {
            return Some(candidate);
        }
    }
    None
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
        out.extend(versioned_pwsh(
            local
                .join("Microsoft")
                .join("WindowsApps"),
        ));
        // Store / user install layouts.
        out.push(
            local
                .join("Microsoft")
                .join("WindowsApps")
                .join("pwsh.exe"),
        );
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
    versions.sort_by(|a, b| a.0.cmp(&b.0));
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

fn inject_pwsh(builder: &mut CommandBuilder) {
    if builder.is_default_prog() {
        // Empty argv means portable-pty's ComSpec path; leave cmd alone.
        return;
    }
    let argv = builder.get_argv();
    if argv_has_pwsh_script_flag(argv) {
        return;
    }
    let Ok(script) = scripts::ensure_script(ScriptKind::MinaPs1) else {
        return;
    };
    let path = script.to_string_lossy().replace('\'', "''");
    let command = format!(". '{path}'");
    let mut next = Vec::with_capacity(argv.len() + 3);
    next.push(argv[0].clone());
    for arg in argv.iter().skip(1) {
        next.push(arg.clone());
    }
    if !argv_has_flag(argv, "-NoLogo") && !argv_has_flag(argv, "-nologo") {
        next.push(OsStr::new("-NoLogo").into());
    }
    if !argv_has_flag(argv, "-NoExit") && !argv_has_flag(argv, "-noexit") {
        next.push(OsStr::new("-NoExit").into());
    }
    next.push(OsStr::new("-Command").into());
    next.push(command.into());
    *builder.get_argv_mut() = next;
}

fn inject_bash(builder: &mut CommandBuilder) {
    if builder.is_default_prog() {
        return;
    }
    let argv = builder.get_argv();
    if argv_has_bash_c(argv) || argv_has_flag(argv, "--posix") {
        return;
    }

    let Ok(script) = scripts::ensure_script(ScriptKind::GhosttyBash) else {
        return;
    };
    // bash-preexec must sit next to ghostty.bash (sourced by relative path).
    let _ = scripts::ensure_script(ScriptKind::BashPreexec);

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
    *builder.get_argv_mut() = next;
}

fn argv_has_flag(argv: &[std::ffi::OsString], flag: &str) -> bool {
    argv.iter().any(|arg| {
        arg.eq_ignore_ascii_case(flag)
            || arg
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(flag))
    })
}

fn argv_has_pwsh_script_flag(argv: &[std::ffi::OsString]) -> bool {
    argv.iter().any(|arg| {
        let s = arg.to_string_lossy();
        let lower = s.to_ascii_lowercase();
        lower == "-command"
            || lower == "-c"
            || lower == "-file"
            || lower == "-f"
            || lower == "-encodedcommand"
            || lower == "-enc"
    })
}

fn argv_has_bash_c(argv: &[std::ffi::OsString]) -> bool {
    argv.iter().any(|arg| {
        let s = arg.to_string_lossy();
        if s == "-c" || s == "--command" {
            return true;
        }
        // Combined short options containing `c` (e.g. `-ic`).
        s.len() > 1
            && s.starts_with('-')
            && !s.starts_with("--")
            && s.as_bytes().iter().skip(1).any(|&b| b == b'c')
    })
}

/// Directory used for extracted shell-integration scripts.
pub fn script_cache_dir() -> Option<PathBuf> {
    scripts::cache_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::ShellIntegrationFeatures;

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
        assert!(features_env_value(&ShellIntegrationFeatures {
            cursor: false,
            sudo: false,
            title: false,
            ssh_env: false,
            ssh_terminfo: false,
            path: false,
        }, true)
        .is_none());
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
        assert!(argv[command + 1].contains("mina.ps1"));
        assert_eq!(
            builder
                .get_env("MINA_SHELL_INTEGRATION")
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
