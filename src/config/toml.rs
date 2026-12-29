//! TOML document paths map to the same value validators used by themes and CLI overrides.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use toml_edit::{Document, DocumentMut, Item, Table, TableLike, Value};

use super::{Config, Entry, Origin, Phase, file, formatter};
use crate::input::{
    binding::{Action, Set},
    pane::PaneAction,
};

// Keep external names independent of the spelling used by Ghostty theme files.
macro_rules! settings {
    ($($section:literal => { $($name:ident: $key:literal),* $(,)? }),* $(,)?) => {
        const SETTINGS: &[(&str, &str)] = &[
            ("include", "config-file"),
            $($( (concat!($section, ".", stringify!($name)), $key), )*)*
        ];
    };
}

settings! {
    "ui" => { font: "ui:font-family" },
    "input" => { remap: "key-remap", send: "input" },
    "appearance" => {
        theme: "theme", opacity: "background-opacity", blur: "background-blur",
        blur_unfocused: "background-blur-unfocused", cell_opacity: "background-opacity-cells",
        faint_opacity: "faint-opacity", contrast: "minimum-contrast", blending: "alpha-blending",
    },
    "appearance.image" => {
        path: "background-image", opacity: "background-image-opacity",
        position: "background-image-position", fit: "background-image-fit", repeat: "background-image-repeat",
    },
    "colors" => {
        background: "background", foreground: "foreground", bold: "bold-color",
        selection_background: "selection-background", selection_foreground: "selection-foreground",
        palette: "palette", generate: "palette-generate", harmonious: "palette-harmonious",
    },
    "search" => {
        foreground: "search-foreground", background: "search-background",
        selected_foreground: "search-selected-foreground", selected_background: "search-selected-background",
    },
    "font" => {
        family: "font-family", size: "font-size", ligatures: "font-ligatures", style: "font-style",
        bold: "font-family-bold", italic: "font-family-italic", bold_italic: "font-family-bold-italic",
        bold_style: "font-style-bold", italic_style: "font-style-italic", bold_italic_style: "font-style-bold-italic",
        features: "font-feature", variations: "font-variation", bold_variations: "font-variation-bold",
        italic_variations: "font-variation-italic", bold_italic_variations: "font-variation-bold-italic",
        synthetic_style: "font-synthetic-style", thicken: "font-thicken", strength: "font-thicken-strength",
        codepoints: "font-codepoint-map", shaping_break: "font-shaping-break",
        freetype: "freetype-load-flags", grapheme_width: "grapheme-width-method",
    },
    "font.adjust" => {
        cell_width: "adjust-cell-width", cell_height: "adjust-cell-height", baseline: "adjust-font-baseline",
        underline_position: "adjust-underline-position", underline_thickness: "adjust-underline-thickness",
        strikethrough_position: "adjust-strikethrough-position", strikethrough_thickness: "adjust-strikethrough-thickness",
        overline_position: "adjust-overline-position", overline_thickness: "adjust-overline-thickness",
        cursor_thickness: "adjust-cursor-thickness", cursor_height: "adjust-cursor-height",
        box_thickness: "adjust-box-thickness", icon_height: "adjust-icon-height",
    },
    "window" => {
        title: "title", width: "window-width", height: "window-height", decoration: "window-decoration",
        shadow: "window-shadow", corners: "window-corners", theme: "window-theme", save_state: "window-save-state",
        inherit_font_size: "window-inherit-font-size", inherit_cwd: "window-inherit-working-directory",
        vsync: "window-vsync", title_font: "window-title-font-family", subtitle: "window-subtitle",
        colorspace: "window-colorspace", x: "window-position-x", y: "window-position-y",
        step_resize: "window-step-resize", titlebar_background: "window-titlebar-background",
        titlebar_foreground: "window-titlebar-foreground", drag_handle: "drag-handle",
        resize_overlay: "resize-overlay", overlay_position: "resize-overlay-position",
        overlay_duration: "resize-overlay-duration", maximize: "maximize", fullscreen: "fullscreen",
    },
    "window.padding" => {
        x: "window-padding-x", y: "window-padding-y", balance: "window-padding-balance", color: "window-padding-color",
    },
    "tab" => { inherit_cwd: "tab-inherit-working-directory", position: "window-new-tab-position", bar: "window-show-tab-bar" },
    "pane" => {
        gap: "pane:gap", outer_gap: "pane:outer-gap", radius: "pane:corner-radius",
        focus_follows_mouse: "pane:focus-follows-mouse", animation: "pane:animation-speed",
        swap_duration: "pane:swap-duration", unfocused_opacity: "pane:unfocused-opacity",
        unfocused_fill: "pane:unfocused-fill", divider: "pane:divider-color",
        preserve_zoom: "pane:preserve-zoom", inherit_cwd: "split-inherit-working-directory",
    },
    "pane.border" => { width: "pane:border-width", color: "pane:border-color", focused: "pane:focus-border-color" },
    "pane.float" => { opacity: "pane:float-opacity", blur: "pane:float-blur", radius: "pane:float-corner-radius" },
    "zoom" => { scroll: "zoom:scroll-to-zoom", step: "zoom:step", duration: "zoom:duration" },
    "cursor" => {
        style: "cursor-style", blink: "cursor-style-blink", opacity: "cursor-opacity",
        color: "cursor-color", text: "cursor-text", click_to_move: "cursor-click-to-move",
    },
    "cursor.trail" => {
        stationary: "cursor-trail:stationary", decay: "cursor-trail:decay",
        threshold: "cursor-trail:start-threshold", color: "cursor-trail:color", hopping: "cursor-trail:terminal-hopping",
    },
    "mouse" => {
        hide_while_typing: "mouse-hide-while-typing", scroll_multiplier: "mouse-scroll-multiplier",
        shift_capture: "mouse-shift-capture", reporting: "mouse-reporting", image_click: "image-click",
        click_interval: "click-repeat-interval", right_click: "right-click-action", middle_click: "middle-click-action",
    },
    "scrollback" => {
        pixel_scroll: "scrollback:pixel-scroll", lines: "scrollback-limit-lines", bytes: "scrollback-limit-bytes",
        compression: "scrollback-compression", scrollbar: "scrollbar", to_bottom: "scroll-to-bottom",
    },
    "clipboard" => {
        read: "clipboard-read", write: "clipboard-write", write_limit: "clipboard-write-limit-bytes",
        trim: "clipboard-trim-trailing-spaces", paste_protection: "clipboard-paste-protection",
        bracketed_safe: "clipboard-paste-bracketed-safe", copy_on_select: "copy-on-select", codepoints: "clipboard-codepoint-map",
    },
    "selection" => { clear_on_typing: "selection-clear-on-typing", clear_on_copy: "selection-clear-on-copy", word_chars: "selection-word-chars" },
    "terminal" => {
        cwd: "working-directory", command: "command", initial_command: "initial-command", env: "env",
        term: "term", integration: "shell-integration", features: "shell-integration-features",
        title_report: "title-report", image_storage: "image-storage-limit", color_report: "osc-color-report-format",
        progress: "progress-style", wait_after_command: "wait-after-command", abnormal_exit: "abnormal-command-exit-runtime",
        enquiry_response: "enquiry-response", allow_kam: "vt-kam-allowed", allow_resize: "vt-window-resize-allowed",
        checksum_report: "vt-xt-checksum-report", checksum_extension: "vt-xt-checksum-extension",
    },
    "links" => { rules: "link", url: "link-url", osc8: "link-osc8", previews: "link-previews" },
    "ssh" => { auth: "ssh-auth", backend: "ssh-backend", authorization_lifetime: "ssh-authorization-lifetime" },
    "app" => {
        editor: "editor", language: "language", class: "class", x11_instance: "x11-instance-name",
        notifications: "app-notifications", desktop_notifications: "desktop-notifications",
        auto_update: "auto-update", update_channel: "auto-update-channel",
        confirm_close: "confirm-close-surface", quit_on_close: "quit-after-last-window-closed",
        quit_delay: "quit-after-last-window-closed-delay", initial_window: "initial-window",
        undo_timeout: "undo-timeout", async_backend: "async-backend", default_files: "config-default-files",
        shaders: "custom-shader", shader_animation: "custom-shader-animation",
    },
    "notify" => { on_finish: "notify-on-command-finish", action: "notify-on-command-finish-action", after: "notify-on-command-finish-after" },
    "bell" => { features: "bell-features", path: "bell-audio-path", volume: "bell-audio-volume" },
    "quick" => {
        position: "quick-terminal-position", size: "quick-terminal-size", screen: "quick-terminal-screen",
        duration: "quick-terminal-animation-duration", autohide: "quick-terminal-autohide",
        space: "quick-terminal-space-behavior", keyboard: "quick-terminal-keyboard-interactivity",
    },
    "linux" => {
        cgroup: "linux-cgroup", memory_limit: "linux-cgroup-memory-limit", process_limit: "linux-cgroup-processes-limit",
        hard_fail: "linux-cgroup-hard-fail",
    },
    "gtk" => {
        opengl_debug: "gtk-opengl-debug", single_instance: "gtk-single-instance", titlebar: "gtk-titlebar",
        tabs_location: "gtk-tabs-location", tabs_inverted: "gtk-tabs-inverted",
        hide_maximized: "gtk-titlebar-hide-when-maximized", toolbar_style: "gtk-toolbar-style",
        titlebar_style: "gtk-titlebar-style", wide_tabs: "gtk-wide-tabs", horizontal_scroll: "gtk-horizontal-tab-scroll",
        css: "gtk-custom-css", quick_layer: "gtk-quick-terminal-layer", quick_namespace: "gtk-quick-terminal-namespace",
    },
    "macos" => {
        fullscreen: "macos-non-native-fullscreen", buttons: "macos-window-buttons", titlebar_style: "macos-titlebar-style",
        proxy_icon: "macos-titlebar-proxy-icon", dock_drop: "macos-dock-drop-behavior", option_as_alt: "macos-option-as-alt",
        shadow: "macos-window-shadow", hidden: "macos-hidden", secure_input: "macos-auto-secure-input",
        secure_indicator: "macos-secure-input-indication", applescript: "macos-applescript", icon: "macos-icon",
        custom_icon: "macos-custom-icon", icon_frame: "macos-icon-frame", icon_ghost: "macos-icon-ghost-color",
        icon_screen: "macos-icon-screen-color", shortcuts: "macos-shortcuts",
    },
}

pub(crate) fn field(path: &str) -> Option<&'static str> {
    SETTINGS
        .iter()
        .find(|(name, _)| *name == path)
        .map(|(_, key)| *key)
}

fn output_value(raw: &str) -> Value {
    if let Ok(b) = raw.parse::<bool>() {
        return b.into();
    }
    if let Ok(n) = raw.parse::<i64>()
        && n.to_string() == raw
    {
        return n.into();
    }
    if let Ok(n) = raw.parse::<f64>()
        && n.is_finite()
        && n.to_string() == raw
    {
        return n.into();
    }
    super::value::unquote(raw).into()
}

pub(crate) fn keys(config: &Config) -> Table {
    fn visit(set: &Set, prefix: &str, table: &mut Table) {
        for (trigger, binding) in &set.bindings {
            let trigger = format!("{prefix}{trigger}");
            if let Some(child) = binding.as_leader() {
                visit(child, &format!("{trigger}>"), table);
            } else if let Some(leaf) = binding.as_leaf() {
                let value = match &leaf.action {
                    Action::Pane(pane) => pane
                        .serialize(toml_edit::ser::ValueSerializer::new())
                        .expect("pane arguments serialize"),
                    Action::RunAction(name) => {
                        let mut script = toml_edit::InlineTable::new();
                        script.insert("action", "script.run".into());
                        script.insert("name", name.as_str().into());
                        Value::InlineTable(script)
                    }
                    action => Value::from(action.to_string()),
                };
                table.insert(
                    &formatter::binding_trigger(&trigger, leaf),
                    Item::Value(value),
                );
            }
        }
    }
    let mut table = Table::new();
    visit(&config.keybinds.set, "", &mut table);
    table.sort_values();
    table
}

pub(crate) fn format(config: &Config, defaults: &Config, mode: formatter::Mode) -> DocumentMut {
    let mut doc = DocumentMut::new();
    let formatted = formatter::format_with(config, defaults, mode);
    let mut fields = std::collections::HashMap::<_, Vec<Value>>::new();
    for line in formatted.lines() {
        if let Some((key, raw)) = line.split_once(" = ")
            && key != "keybind"
        {
            fields.entry(key).or_default().push(output_value(raw));
        }
    }
    for &(path, key) in SETTINGS {
        let Some(mut values) = fields.remove(key) else {
            continue;
        };
        let (section, name) = path.rsplit_once('.').unwrap_or(("", path));
        let mut table = doc.as_table_mut();
        for part in section.split('.').filter(|s| !s.is_empty()) {
            table = table
                .entry(part)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .unwrap();
        }
        let value = if values.len() == 1 {
            values.pop().unwrap()
        } else {
            Value::Array(values.into_iter().collect())
        };
        table.insert(name, Item::Value(value));
    }
    let mut bindings = keys(config);
    if mode == formatter::Mode::ChangesOnly {
        let original = keys(defaults);
        for (trigger, _) in original.iter() {
            if !bindings.contains_key(trigger)
                && !bindings
                    .iter()
                    .any(|(name, _)| name.starts_with(&format!("{trigger}>")))
            {
                bindings.insert(trigger, toml_edit::value("unbind"));
            }
        }
        bindings.retain(|name, value| {
            original
                .get(name)
                .is_none_or(|old| old.to_string() != value.to_string())
        });
    }
    if !bindings.is_empty() {
        doc.insert("keys", Item::Table(bindings));
    }
    doc
}

#[derive(Debug, Clone)]
pub(super) struct Binding {
    trigger: String,
    action: Action,
}

impl Binding {
    fn parse(trigger: &str, value: &Value) -> Result<Self> {
        let action = if let Some(name) = value.as_str() {
            Action::parse(name)?
        } else {
            let table = value
                .as_inline_table()
                .context("expected an action name or inline table")?;
            match table.get("action").and_then(Value::as_str) {
                Some("script.run") => {
                    let name = table
                        .get("name")
                        .and_then(Value::as_str)
                        .context("script.run requires name")?;
                    ensure!(
                        table.len() == 2 && crate::user_actions::valid_name(name),
                        "invalid script.run arguments"
                    );
                    Action::RunAction(name.into())
                }
                _ => Action::Pane(PaneAction::deserialize(value.clone().into_deserializer())?),
            }
        };
        Ok(Self {
            trigger: trigger.into(),
            action,
        })
    }

    pub(super) fn apply(&self, set: &mut Set) -> Result<(), crate::input::binding::Error> {
        set.bind(&self.trigger, self.action.clone())
    }
}

fn scalar(value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.value().clone()),
        Value::Boolean(v) => Ok(v.value().to_string()),
        Value::Integer(v) => Ok(v.value().to_string()),
        Value::Float(v) if v.value().is_finite() => Ok(v.value().to_string()),
        _ => bail!("expected a string, boolean or finite number"),
    }
}

impl Config {
    pub fn load_toml(&mut self, source: &str, path: &Path) {
        let source = file::strip_bom(source);
        let origin = |offset: usize| Origin {
            path: path.to_owned(),
            line: source.as_bytes()[..offset]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1,
        };
        match Document::parse(source) {
            Ok(doc) => self.table(doc.as_table(), "", &origin),
            Err(err) => self.push_diagnostic(
                Some(origin(err.span().map_or(0, |s| s.start))),
                "TOML",
                err.message(),
            ),
        }
    }

    fn table(&mut self, table: &dyn TableLike, prefix: &str, origin: &impl Fn(usize) -> Origin) {
        for (key, item) in table.iter() {
            let path = if prefix.is_empty() {
                key.into()
            } else {
                format!("{prefix}.{key}")
            };
            let location = origin(item.span().map_or(0, |s| s.start));
            if prefix != "keys"
                && let Some(child) = item.as_table_like()
            {
                let section = format!("{path}.");
                if path == "keys" || SETTINGS.iter().any(|(name, _)| name.starts_with(&section)) {
                    self.table(child, &path, origin);
                } else {
                    self.push_diagnostic(Some(location), &path, "unknown section");
                }
                continue;
            }
            if let Err(err) = self.toml_setting(&path, key, prefix, item, &location) {
                self.push_diagnostic(Some(location), &path, err.to_string());
            }
        }
    }

    fn toml_setting(
        &mut self,
        path: &str,
        key: &str,
        prefix: &str,
        item: &Item,
        origin: &Origin,
    ) -> Result<()> {
        let value = item.as_value().context("expected a value")?;
        let mut entry = Entry {
            key: String::new(),
            value: None,
            binding: None,
            origin: Some(origin.clone()),
            phase: Phase::Config,
            condition: None,
        };
        if prefix == "keys" {
            entry.key = "keybind".into();
            entry.binding = Some(Box::new(Binding::parse(key, value)?));
            return self.record_toml(entry);
        }
        entry.key = field(path).context("unknown field")?.into();
        if let Some(array) = value.as_array() {
            let values = array.iter().map(scalar).collect::<Result<Vec<_>>>()?;
            match path {
                "cursor.trail.decay" | "cursor.trail.threshold" => {
                    entry.value = Some(values.join(" "))
                }
                "window.padding.x" | "window.padding.y" => entry.value = Some(values.join(",")),
                "include"
                | "input.remap"
                | "input.send"
                | "links.rules"
                | "font.family"
                | "font.bold"
                | "font.italic"
                | "font.bold_italic"
                | "font.features"
                | "font.variations"
                | "font.bold_variations"
                | "font.italic_variations"
                | "font.bold_italic_variations"
                | "font.codepoints"
                | "clipboard.codepoints"
                | "colors.palette"
                | "terminal.env"
                | "app.shaders"
                | "gtk.css" => {
                    for value in values {
                        entry.value = Some(value);
                        self.record_toml(entry.clone())?;
                    }
                    return Ok(());
                }
                _ => bail!("expected a scalar"),
            }
        } else {
            entry.value = Some(scalar(value)?);
        }
        self.record_toml(entry)
    }

    fn record_toml(&mut self, entry: Entry) -> Result<()> {
        self.apply_entry(&entry, true)
            .map_err(|err| anyhow::anyhow!(err.message()))?;
        if !matches!(entry.key.as_str(), "theme" | "config-file") {
            self.replay.push(entry);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_changes_round_trip() {
        let mut defaults = Config::default();
        defaults.finalize();
        let mut config = Config::default();
        config.load_toml(
            r#"
            [font]
            family = ["First", "Second"]
            size = 15
            [keys]
            "alt+v" = { action = "pane.split", direction = "right", profile = "py" }
            "ctrl+t" = "unbind"
            "ctrl+a>b" = { action = "script.run", name = "picker" }
        "#,
            Path::new("config.toml"),
        );
        config.finalize();
        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        for mode in [formatter::Mode::All, formatter::Mode::ChangesOnly] {
            let output = format(&config, &defaults, mode).to_string();
            let mut copy = Config::default();
            copy.load_toml(&output, Path::new("copy.toml"));
            copy.finalize();
            assert!(copy.diagnostics().is_empty(), "{:?}", copy.diagnostics());
            assert_eq!(keys(&copy).to_string(), keys(&config).to_string());
            assert_eq!(copy.font.family.0, ["First", "Second"]);
            assert_eq!(copy.font.size, 15.0);
        }
    }

    #[test]
    fn rejects_flat_fields_bad_types_and_duplicate_keys() {
        for source in [
            "font-size = 12",
            "font.size = [12]",
            "font.size = 12\nfont.size = 15",
            "[keys]\na = {action='pane.float', direction='up'}",
            "[keys]\na = 'new_split:right'",
        ] {
            let mut config = Config::default();
            config.load_toml(source, Path::new("config.toml"));
            assert!(!config.diagnostics().is_empty(), "{source}");
        }
    }

    #[test]
    fn relative_includes_use_toml_and_themes_use_ghostty_syntax() {
        let dir = tempfile::tempdir().unwrap();
        let theme = dir.path().join("theme");
        std::fs::write(&theme, "background = #123456\nfont-size = 13\n").unwrap();
        std::fs::write(
            dir.path().join("font.toml"),
            "[font]\nsize = 15\nfamily = ['First', 'Second']\n",
        )
        .unwrap();
        let mut config = Config::default();
        config.load_toml(
            &format!(
                "include = ['font.toml']\nappearance.theme = '{}'",
                theme.display()
            ),
            &dir.path().join("config.toml"),
        );
        config.load_pending_includes();
        config.finalize();
        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        assert_eq!(config.font.size, 15.0);
        assert_eq!(config.font.family.0, ["First", "Second"]);
        assert!(config.format_config().contains("#123456"));
    }
}
