//! Application-level configuration.
//!
//! This ports the process, command, notification, bell, shell-integration, and
//! auto-update fields of Ghostty's `src/config/Config.zig`, plus
//! `src/config/command.zig` and parts of `RepeatableStringMap.zig`.
//!
//! # Divergence from Ghostty
//!
//! - `Command` owns `String`s and does not expose the C API representation.
//! - `RepeatableStringMap` is an ordered `Vec` of pairs; Ghostty uses an
//!   `ArrayHashMap`. Insertion order is preserved and values are replaced in
//!   place for duplicate keys.
//! - Paths become absolute during theme/CLI loading; `bell-audio-path` and
//!   `custom-shader` are expanded like `config-file` entries.
//! - Runtime behavior (launching commands, playing bells, checking for
//!   updates) is not implemented.

use super::path::PathValue;
use super::value::{Duration, ValueError, config_enum, flags_struct};

config_enum! {
    /// Whether closing a surface asks for confirmation.
    ///
    /// Mirrors `Config.ConfirmCloseSurface`.
    pub enum ConfirmCloseSurface {
        /// Never confirm.
        False = "false",
        /// Confirm only when a process is running.
        #[default]
        True = "true",
        /// Always confirm.
        Always = "always",
    }
}

config_enum! {
    /// When custom shaders animate.
    ///
    /// Mirrors `Config.CustomShaderAnimation`.
    pub enum CustomShaderAnimation {
        /// Never animate.
        False = "false",
        /// Animate only when the terminal is focused.
        #[default]
        True = "true",
        /// Always animate.
        Always = "always",
    }
}

config_enum! {
    /// When to notify that a command finished.
    ///
    /// Mirrors `Config.NotifyOnCommandFinish`.
    pub enum NotifyOnCommandFinish {
        /// Never notify.
        #[default]
        Never = "never",
        /// Notify when the surface is not focused.
        Unfocused = "unfocused",
        /// Always notify.
        Always = "always",
    }
}

flags_struct! {
    /// How a command-finished notification is delivered.
    ///
    /// Mirrors `Config.NotifyOnCommandFinishAction`.
    pub struct NotifyOnCommandFinishAction {
        /// Ring the bell.
        bell = "bell" : true,
        /// Show a desktop notification.
        notify = "notify" : false,
    }
}

config_enum! {
    /// Authentication selected for +ssh attachments.
    pub enum SshAuth {
        Ssh = "ssh",
        Device = "device",
        #[default]
        Auto = "auto",
    }
}

config_enum! {
    /// Transport for persistent remote sessions.
    pub enum SshBackend {
        #[default]
        Embedded = "embedded",
        OpenSsh = "openssh",
    }
}

config_enum! {
    /// The shell integration injection mode.
    ///
    /// Mirrors `Config.ShellIntegration`.
    pub enum ShellIntegration {
        /// Do not inject.
        None = "none",
        /// Detect the shell from its filename.
        #[default]
        Detect = "detect",
        /// Bash.
        Bash = "bash",
        /// Elvish.
        Elvish = "elvish",
        /// Fish.
        Fish = "fish",
        /// Nushell.
        Nushell = "nushell",
        /// Zsh.
        Zsh = "zsh",
    }
}

flags_struct! {
    /// Shell integration features.
    ///
    /// Mirrors `Config.ShellIntegrationFeatures`.
    pub struct ShellIntegrationFeatures {
        /// Restore the configured cursor shape at the prompt.
        cursor = "cursor" : true,
        /// Enable sudo detection.
        sudo = "sudo" : false,
        /// Set the terminal title.
        title = "title" : true,
        /// Set SSH environment variables.
        ssh_env = "ssh-env" : false,
        /// Set the SSH terminfo.
        ssh_terminfo = "ssh-terminfo" : false,
        /// Add Teal's executable directory to the shell's PATH.
        path = "path" : true,
    }
}

flags_struct! {
    /// In-app notification categories.
    ///
    /// Mirrors `Config.AppNotifications`.
    pub struct AppNotifications {
        /// Notify on clipboard copy.
        clipboard_copy = "clipboard-copy" : true,
        /// Notify on configuration reload.
        config_reload = "config-reload" : true,
    }
}

flags_struct! {
    /// Bell features.
    ///
    /// Mirrors `Config.BellFeatures`.
    pub struct BellFeatures {
        /// Use the system bell.
        system = "system" : false,
        /// Play an audio file.
        audio = "audio" : false,
        /// Request attention from the window manager.
        attention = "attention" : true,
        /// Add a bell to the title.
        title = "title" : true,
        /// Draw a border around the surface.
        border = "border" : false,
    }
}

config_enum! {
    /// Auto-update behavior.
    ///
    /// Mirrors `Config.AutoUpdate`.
    pub enum AutoUpdate {
        /// Disable updates.
        #[default]
        Off = "off",
        /// Check for updates.
        Check = "check",
        /// Download updates.
        Download = "download",
    }
}

config_enum! {
    /// The release channel used for updates.
    ///
    /// Mirrors `build_config.ReleaseChannel`.
    pub enum AutoUpdateChannel {
        /// Pre-release builds from every commit.
        #[default]
        Tip = "tip",
        /// Stable tagged releases.
        Stable = "stable",
    }
}

/// The working directory for a new terminal.
///
/// Mirrors `Config.WorkingDirectory`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkingDirectory {
    /// The user's home directory, resolved during `finalize`.
    Home,
    /// The launching process's working directory.
    Inherit,
    /// An explicit path, possibly starting with `~/`.
    Path(String),
}

impl WorkingDirectory {
    /// Parse `home`, `inherit`, or a path. Surrounding quotes are stripped.
    pub fn parse(value: &str) -> Result<Self, ValueError> {
        let value = value.trim_matches([' ', '\t', '\n', '\r']);
        if value.is_empty() {
            return Err(ValueError::ValueRequired);
        }
        let value = super::value::unquote(value);

        match value {
            "home" => Ok(Self::Home),
            "inherit" => Ok(Self::Inherit),
            path => Ok(Self::Path(path.to_owned())),
        }
    }

    /// Expand a leading `~/` during `finalize`.
    pub fn finalize(&mut self) {
        let Self::Path(path) = self else {
            return;
        };
        let Some(rest) = path.strip_prefix("~/") else {
            return;
        };
        if let Some(home) = super::path::home_dir() {
            let mut joined = home;
            for component in rest.split(['/', '\\']).filter(|part| !part.is_empty()) {
                joined.push(component);
            }
            *self = Self::Path(joined.to_string_lossy().into_owned());
        }
    }

    /// The configured path, or `None` for `home` and `inherit`.
    pub fn value(&self) -> Option<&str> {
        match self {
            Self::Path(path) => Some(path),
            Self::Home | Self::Inherit => None,
        }
    }
}

/// A command to launch in a new terminal.
///
/// Mirrors `config/command.zig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Arguments executed directly.
    Direct(Vec<String>),
    /// A string expanded by the shell.
    Shell(String),
}

impl Command {
    /// Parse `direct:...`, `shell:...`, or a shell-expanded command.
    pub fn parse(value: Option<&str>) -> Result<Self, ValueError> {
        let input = value.ok_or(ValueError::ValueRequired)?;
        let trimmed = input.trim_matches(' ');
        if trimmed.is_empty() {
            return Err(ValueError::ValueRequired);
        }

        let (direct, rest) = match trimmed.split_once(':') {
            Some(("direct", rest)) => (true, rest),
            Some(("shell", rest)) => (false, rest),
            _ => (false, trimmed),
        };

        if direct {
            let args: Vec<String> = rest
                .split(' ')
                .filter(|arg| !arg.is_empty())
                .map(str::to_owned)
                .collect();
            if args.is_empty() {
                return Err(ValueError::ValueRequired);
            }
            Ok(Self::Direct(args))
        } else {
            let command = rest.trim_matches(' ');
            if command.is_empty() {
                return Err(ValueError::ValueRequired);
            }
            Ok(Self::Shell(command.to_owned()))
        }
    }

    /// A human-readable single-string form.
    pub fn as_command_string(&self) -> String {
        match self {
            Self::Shell(command) => command.clone(),
            Self::Direct(args) => args.join(" "),
        }
    }
}

/// A repeatable `key=value` map with removal and reset support.
///
/// Mirrors `config/RepeatableStringMap.zig`. An empty value clears the map, an
/// empty right-hand side removes the key, and any other value inserts or
/// replaces it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepeatableStringMap {
    /// Entries in insertion order.
    pub entries: Vec<(String, String)>,
}

impl RepeatableStringMap {
    /// Apply one configured value.
    pub fn parse(&mut self, value: &str) -> Result<(), ValueError> {
        if value.is_empty() {
            self.entries.clear();
            return Ok(());
        }

        let (key, value) = value.split_once('=').ok_or(ValueError::ValueRequired)?;
        let key = key.trim_matches([' ', '\t']);
        let value = value.trim_matches([' ', '\t']);

        if value.is_empty() {
            self.entries.retain(|(existing, _)| existing != key);
            return Ok(());
        }

        match self
            .entries
            .iter_mut()
            .find(|(existing, _)| existing == key)
        {
            Some((_, existing)) => *existing = value.to_owned(),
            None => self.entries.push((key.to_owned(), value.to_owned())),
        }
        Ok(())
    }

    /// Number of entries.
    pub const fn count(&self) -> usize {
        self.entries.len()
    }

    /// Look up a key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    }

    /// Iterate over entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
    }
}

/// Process, command, notification, bell, and update options.
#[derive(Debug, Clone, PartialEq)]
pub struct AppConfig {
    /// `language`.
    pub language: Option<String>,
    /// `class`.
    pub class: Option<String>,
    /// `x11-instance-name`.
    pub x11_instance_name: Option<String>,
    /// `working-directory`.
    pub working_directory: Option<WorkingDirectory>,
    /// `command`.
    pub command: Option<Command>,
    /// `initial-command`.
    pub initial_command: Option<Command>,
    /// Preferred editor command line for files opened by Teal.
    pub editor: Option<String>,
    /// `env`.
    pub env: RepeatableStringMap,
    /// `notify-on-command-finish`.
    pub notify_on_command_finish: NotifyOnCommandFinish,
    /// `notify-on-command-finish-action`.
    pub notify_on_command_finish_action: NotifyOnCommandFinishAction,
    /// `notify-on-command-finish-after`.
    pub notify_on_command_finish_after: Duration,
    /// `bell-features`.
    pub bell_features: BellFeatures,
    /// `bell-audio-path`.
    pub bell_audio_path: Option<PathValue>,
    /// `bell-audio-volume`, from `0.0` to `1.0`.
    pub bell_audio_volume: f64,
    /// `app-notifications`.
    pub app_notifications: AppNotifications,
    /// `custom-shader`.
    pub custom_shader: Vec<PathValue>,
    /// `custom-shader-animation`.
    pub custom_shader_animation: CustomShaderAnimation,
    /// `auto-update`.
    pub auto_update: Option<AutoUpdate>,
    /// `auto-update-channel`.
    pub auto_update_channel: Option<AutoUpdateChannel>,
    /// `shell-integration`.
    pub shell_integration: ShellIntegration,
    pub ssh_auth: SshAuth,
    pub ssh_backend: SshBackend,
    pub ssh_authorization_lifetime: Option<Duration>,
    /// `shell-integration-features`.
    pub shell_integration_features: ShellIntegrationFeatures,
    /// `config-default-files`. CLI-only in effect.
    pub config_default_files: bool,
    /// `confirm-close-surface`.
    pub confirm_close_surface: ConfirmCloseSurface,
    /// `quit-after-last-window-closed`.
    pub quit_after_last_window_closed: bool,
    /// `quit-after-last-window-closed-delay`.
    pub quit_after_last_window_closed_delay: Option<Duration>,
    /// `initial-window`.
    pub initial_window: bool,
    /// `undo-timeout`.
    pub undo_timeout: Duration,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: None,
            class: None,
            x11_instance_name: None,
            working_directory: None,
            command: None,
            initial_command: None,
            editor: None,
            env: RepeatableStringMap::default(),
            notify_on_command_finish: NotifyOnCommandFinish::Never,
            notify_on_command_finish_action: NotifyOnCommandFinishAction::default(),
            notify_on_command_finish_after: Duration::from_secs(5),
            bell_features: BellFeatures::default(),
            bell_audio_path: None,
            bell_audio_volume: 0.5,
            app_notifications: AppNotifications::default(),
            custom_shader: Vec::new(),
            custom_shader_animation: CustomShaderAnimation::True,
            auto_update: None,
            auto_update_channel: None,
            shell_integration: ShellIntegration::Detect,
            ssh_auth: SshAuth::default(),
            ssh_backend: SshBackend::default(),
            ssh_authorization_lifetime: Some(Duration::from_secs(12 * 3600)),
            shell_integration_features: ShellIntegrationFeatures::default(),
            config_default_files: true,
            confirm_close_surface: ConfirmCloseSurface::True,
            quit_after_last_window_closed: cfg!(target_os = "linux"),
            quit_after_last_window_closed_delay: None,
            initial_window: true,
            undo_timeout: Duration::from_secs(5),
        }
    }
}

impl AppConfig {
    /// Resolve values that Ghostty resolves during `Config.finalize`.
    pub fn finalize(&mut self) {
        if let Some(working_directory) = &mut self.working_directory {
            working_directory.finalize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_authorization_lifetime_round_trips() {
        let mut config = crate::config::Config::default();
        assert_eq!(
            config.app.ssh_authorization_lifetime,
            Some(Duration::from_secs(43200))
        );
        config.load_str("ssh-authorization-lifetime = 2h\n", None);
        assert_eq!(
            config.app.ssh_authorization_lifetime,
            Some(Duration::from_secs(7200))
        );
        config.load_str("ssh-authorization-lifetime = never\n", None);
        assert_eq!(config.app.ssh_authorization_lifetime, None);
        assert!(
            crate::config::formatter::format(&config)
                .contains("ssh-authorization-lifetime = never")
        );
    }

    #[test]
    fn ssh_auth_defaults_to_auto_and_round_trips() {
        let mut config = crate::config::Config::default();
        assert_eq!(config.app.ssh_auth, SshAuth::Auto);
        config.load_str("ssh-auth = device\n", None);
        assert!(config.diagnostics().is_empty());
        assert_eq!(config.app.ssh_auth, SshAuth::Device);
        assert!(crate::config::formatter::format(&config).contains("ssh-auth = device"));
        config.load_str("ssh-auth = ssh\n", None);
        assert_eq!(config.app.ssh_auth, SshAuth::Ssh);
        config.load_str("ssh-auth =\n", None);
        assert_eq!(config.app.ssh_auth, SshAuth::Auto);
    }

    #[test]
    fn ssh_backend_defaults_to_embedded_and_round_trips() {
        let mut config = crate::config::Config::default();
        assert_eq!(config.app.ssh_backend, SshBackend::Embedded);
        config.load_str("ssh-backend = openssh\n", None);
        assert!(config.diagnostics().is_empty());
        assert_eq!(config.app.ssh_backend, SshBackend::OpenSsh);
        assert!(crate::config::formatter::format(&config).contains("ssh-backend = openssh"));
        config.load_str("ssh-backend =\n", None);
        assert_eq!(config.app.ssh_backend, SshBackend::Embedded);
    }

    #[test]
    fn editor_command_round_trips_and_can_be_cleared() {
        let mut config = crate::config::Config::default();
        let editor = r#""C:\Program Files\Editor\editor.exe" --wait"#;
        config.load_str(&format!("editor = {editor}\n"), None);
        assert!(config.diagnostics().is_empty());
        assert_eq!(config.app.editor.as_deref(), Some(editor));

        let formatted = crate::config::formatter::format(&config);
        let mut copy = crate::config::Config::default();
        copy.load_str(&formatted, None);
        assert_eq!(copy.app.editor.as_deref(), Some(editor));
        copy.load_str("editor =\n", None);
        assert_eq!(copy.app.editor, None);
    }

    // Mirrors `Config.WorkingDirectory` "parseCLI".
    #[test]
    fn parses_working_directory() {
        assert_eq!(
            WorkingDirectory::parse("inherit"),
            Ok(WorkingDirectory::Inherit)
        );
        assert_eq!(WorkingDirectory::parse("home"), Ok(WorkingDirectory::Home));
        assert_eq!(
            WorkingDirectory::parse("~/projects/ghostty"),
            Ok(WorkingDirectory::Path("~/projects/ghostty".into()))
        );
        assert_eq!(
            WorkingDirectory::parse("\"/tmp path\""),
            Ok(WorkingDirectory::Path("/tmp path".into()))
        );
    }

    // Mirrors `WorkingDirectory` "finalize".
    #[test]
    fn finalizes_working_directory() {
        let mut wd = WorkingDirectory::Path("~/projects/ghostty".into());
        wd.finalize();

        let expected = super::super::path::home_dir()
            .map(|home| home.join("projects").join("ghostty"))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~/projects/ghostty".to_owned());
        assert_eq!(wd.value(), Some(expected.as_str()));
    }

    // Mirrors `Command` "parseCLI errors".
    #[test]
    fn rejects_empty_commands() {
        assert_eq!(Command::parse(None), Err(ValueError::ValueRequired));
        assert_eq!(Command::parse(Some("")), Err(ValueError::ValueRequired));
        assert_eq!(Command::parse(Some(" ")), Err(ValueError::ValueRequired));
        assert_eq!(
            Command::parse(Some("direct:")),
            Err(ValueError::ValueRequired)
        );
        assert_eq!(
            Command::parse(Some("shell:")),
            Err(ValueError::ValueRequired)
        );
    }

    // Mirrors `Command` "parseCLI shell expanded".
    #[test]
    fn parses_shell_command() {
        assert_eq!(
            Command::parse(Some("echo hello")),
            Ok(Command::Shell("echo hello".into()))
        );
        assert_eq!(
            Command::parse(Some(" echo hello ")),
            Ok(Command::Shell("echo hello".into()))
        );
    }

    // Mirrors `Command` "parseCLI direct".
    #[test]
    fn parses_direct_command() {
        assert_eq!(
            Command::parse(Some("direct:echo hello")),
            Ok(Command::Direct(vec!["echo".into(), "hello".into()]))
        );
        assert_eq!(
            Command::parse(Some(" direct:  echo hello")),
            Ok(Command::Direct(vec!["echo".into(), "hello".into()]))
        );
        assert_eq!(
            Command::parse(Some("direct:echo   hello")),
            Ok(Command::Direct(vec!["echo".into(), "hello".into()]))
        );
    }

    // Mirrors `config/RepeatableStringMap.zig` "parseCLI".
    #[test]
    fn parses_repeatable_string_map() {
        let mut map = RepeatableStringMap::default();

        assert_eq!(map.parse("A"), Err(ValueError::ValueRequired));

        map.parse("A=B").unwrap();
        map.parse("B=C").unwrap();
        assert_eq!(map.count(), 2);

        map.parse("").unwrap();
        assert_eq!(map.count(), 0);

        map.parse("A=B").unwrap();
        assert_eq!(map.count(), 1);
        map.parse("A=C").unwrap();
        assert_eq!(map.count(), 1);
        assert_eq!(map.get("A"), Some("C"));
    }
}
