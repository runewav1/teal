//! TOML schema shared by configuration files, effective output and CLI overrides.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use toml_edit::{Document, DocumentMut, Item, Table, TableLike, Value};

use super::{Config, Origin, codec::Field, file};
use crate::input::{
    binding::{Action, Set},
    pane::PaneAction,
};

/// Which fields the formatter emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Emit only fields whose formatted value differs from the defaults.
    ChangesOnly,
    /// Emit every set field, including defaults.
    All,
}

fn binding_trigger(trigger: &str, leaf: &crate::input::binding::Leaf) -> String {
    let mut out = String::new();
    if leaf.flags.all {
        out.push_str("all:");
    }
    if leaf.flags.global {
        out.push_str("global:");
    }
    if !leaf.flags.consumed {
        out.push_str("unconsumed:");
    }
    if leaf.flags.local {
        out.push_str("local:");
    }
    if leaf.flags.performable {
        out.push_str("performable:");
    }
    out.push_str(trigger);
    out
}

// Each path addresses the application field itself. The field's Rust type
// supplies both directions of the TOML conversion.
macro_rules! settings {
    ($($section:literal => { $($name:ident: $($field:ident).+),* $(,)? }),* $(,)?) => {
        const PATHS: &[&str] = &[$($(concat!($section, ".", stringify!($name)),)*)*];
        impl Config {
            fn assign(&mut self, path: &str, value: &Value, base: &Path) -> Result<()> {
                match path {
                    $($(concat!($section, ".", stringify!($name)) => self.$($field).+ = Field::read(value, base)?,)*)*
                    _ => bail!("unknown field"),
                }
                Ok(())
            }
            pub(crate) fn setting(&self, path: &str) -> Option<Value> {
                match path {
                    "ssh.authorization_lifetime" if self.app.ssh_authorization_lifetime.is_none() => Some("never".into()),
                    $($(concat!($section, ".", stringify!($name)) => self.$($field).+.write(),)*)*
                    _ => None,
                }
            }
            fn differs(&self, defaults: &Config, path: &str) -> bool {
                match path {
                    $($(concat!($section, ".", stringify!($name)) => self.$($field).+ != defaults.$($field).+,)*)*
                    _ => false,
                }
            }
        }
    };
}

settings! {
    "input" => { remap: key_remap, send: input },
    "appearance" => {
        theme: theme, opacity: background_opacity, blur: background_blur,
        blur_unfocused: background_blur_unfocused, cell_opacity: background.opacity_cells,
        faint_opacity: faint_opacity, contrast: terminal.minimum_contrast, blending: font.alpha_blending,
    },
    "appearance.image" => {
        path: background.image, opacity: background.image_opacity,
        position: background.image_position, fit: background.image_fit, repeat: background.image_repeat,
    },
    "colors" => {
        background: colors.background, foreground: colors.foreground, bold: colors.bold_color,
        selection_background: colors.selection_background, selection_foreground: colors.selection_foreground,
        palette: colors.palette, generate: palette_generate, harmonious: palette_harmonious,
    },
    "search" => {
        foreground: terminal.search_foreground, background: terminal.search_background,
        selected_foreground: terminal.search_selected_foreground, selected_background: terminal.search_selected_background,
    },
    "font" => {
        family: font.family, size: font.size, ligatures: font.ligatures, style: font.style,
        bold: font.family_bold, italic: font.family_italic, bold_italic: font.family_bold_italic,
        bold_style: font.style_bold, italic_style: font.style_italic, bold_italic_style: font.style_bold_italic,
        features: font.feature, variations: font.variation, bold_variations: font.variation_bold,
        italic_variations: font.variation_italic, bold_italic_variations: font.variation_bold_italic,
        synthetic_style: font.synthetic_style, thicken: font.thicken, strength: font.thicken_strength,
        codepoints: font.codepoint_map, shaping_break: font.shaping_break,
        freetype: font.freetype_load_flags, grapheme_width: font.grapheme_width_method,
    },
    "font.adjust" => {
        cell_width: font.adjust_cell_width, cell_height: font.adjust_cell_height, baseline: font.adjust_font_baseline,
        underline_position: font.adjust_underline_position, underline_thickness: font.adjust_underline_thickness,
        strikethrough_position: font.adjust_strikethrough_position, strikethrough_thickness: font.adjust_strikethrough_thickness,
        overline_position: font.adjust_overline_position, overline_thickness: font.adjust_overline_thickness,
        cursor_thickness: font.adjust_cursor_thickness, cursor_height: font.adjust_cursor_height,
        box_thickness: font.adjust_box_thickness, icon_height: font.adjust_icon_height,
    },
    "window" => {
        title: window.title, width: window.width, height: window.height, decoration: window.decorations,
        shadow: window.shadow, corners: window.corners, theme: window.theme, save_state: window.save_state,
        inherit_font_size: window.inherit_font_size, inherit_cwd: window.inherit_working_directory,
        vsync: window.vsync, title_font: window.title_font_family, subtitle: window.subtitle,
        colorspace: window.colorspace, x: window.position_x, y: window.position_y,
        step_resize: window.step_resize, titlebar_background: window.titlebar_background,
        titlebar_foreground: window.titlebar_foreground, drag_handle: window.drag_handle,
        resize_overlay: window.resize_overlay, overlay_position: window.resize_overlay_position,
        overlay_duration: window.resize_overlay_duration, maximize: window.maximize, fullscreen: window.fullscreen,
    },
    "window.padding" => {
        x: window.padding_x, y: window.padding_y, balance: window.padding_balance, color: window.padding_color,
    },
    "tab" => { inherit_cwd: window.tab_inherit_working_directory, position: window.new_tab_position, bar: window.show_tab_bar },
    "pane" => {
        gap: background.pane_gap, outer_gap: background.pane_outer_gap, radius: background.pane_corner_radius,
        focus_follows_mouse: window.focus_follows_mouse, animation: window.pane_animation_speed,
        swap_duration: window.pane_swap_duration, unfocused_opacity: background.unfocused_split_opacity,
        unfocused_fill: background.unfocused_split_fill, divider: background.split_divider_color,
        preserve_zoom: background.split_preserve_zoom, inherit_cwd: window.split_inherit_working_directory,
    },
    "pane.border" => { width: background.border_width, color: background.border_color, focused: background.focus_border_color },
    "pane.float" => { opacity: background.floating_pane_opacity, blur: background.floating_pane_blur, radius: background.floating_pane_corner_radius },
    "zoom" => { scroll: mouse.scroll_to_zoom, step: mouse.scroll_zoom_step, duration: window.pane_zoom_duration },
    "cursor" => {
        style: cursor.style, blink: cursor.blink, opacity: cursor.opacity,
        color: colors.cursor_color, text: colors.cursor_text, click_to_move: cursor.click_to_move,
    },
    "cursor.trail" => {
        stationary: cursor.trail.stationary, decay: cursor.trail.decay,
        threshold: cursor.trail.start_threshold, color: cursor.trail.color, hopping: cursor.trail.terminal_hopping,
    },
    "mouse" => {
        hide_while_typing: mouse.hide_while_typing, scroll_multiplier: mouse.scroll_multiplier,
        shift_capture: terminal.mouse_shift_capture, reporting: terminal.mouse_reporting, image_click: terminal.image_click,
        click_interval: terminal.click_repeat_interval, right_click: terminal.right_click_action, middle_click: terminal.middle_click_action,
    },
    "scrollback" => {
        pixel_scroll: mouse.pixel_scroll, lines: terminal.scrollback_limit_lines, bytes: terminal.scrollback_limit_bytes,
        compression: terminal.scrollback_compression, scrollbar: terminal.scrollbar, to_bottom: terminal.scroll_to_bottom,
    },
    "clipboard" => {
        read: terminal.clipboard_read, write: terminal.clipboard_write, write_limit: terminal.clipboard_write_limit_bytes,
        trim: terminal.clipboard_trim_trailing_spaces, paste_protection: terminal.clipboard_paste_protection,
        bracketed_safe: terminal.clipboard_paste_bracketed_safe, copy_on_select: terminal.copy_on_select, codepoints: font.clipboard_codepoint_map,
    },
    "selection" => { clear_on_typing: terminal.selection_clear_on_typing, clear_on_copy: terminal.selection_clear_on_copy, word_chars: terminal.selection_word_chars },
    "terminal" => {
        cwd: app.working_directory, command: app.command, initial_command: app.initial_command, env: app.env,
        term: terminal.term, integration: app.shell_integration, features: app.shell_integration_features,
        title_report: terminal.title_report, image_storage: terminal.image_storage_limit, color_report: terminal.osc_color_report_format,
        progress: terminal.progress_style, wait_after_command: terminal.wait_after_command, abnormal_exit: terminal.abnormal_command_exit_runtime,
        enquiry_response: terminal.enquiry_response, allow_kam: terminal.vt_kam_allowed, allow_resize: terminal.vt_window_resize_allowed,
        checksum_report: terminal.vt_xt_checksum_report, checksum_extension: terminal.vt_xt_checksum_extension,
    },
    "links" => { url: link_url, osc8: link_osc8, previews: link_previews },
    "ssh" => { auth: app.ssh_auth, backend: app.ssh_backend, authorization_lifetime: app.ssh_authorization_lifetime },
    "app" => {
        editor: app.editor, language: app.language, class: app.class, x11_instance: app.x11_instance_name,
        notifications: app.app_notifications, desktop_notifications: terminal.desktop_notifications,
        auto_update: app.auto_update, update_channel: app.auto_update_channel,
        confirm_close: app.confirm_close_surface, quit_on_close: app.quit_after_last_window_closed,
        quit_delay: app.quit_after_last_window_closed_delay, initial_window: app.initial_window,
        undo_timeout: app.undo_timeout, async_backend: platform.async_backend, default_files: app.config_default_files,
        shaders: app.custom_shader, shader_animation: app.custom_shader_animation,
    },
    "notify" => { on_finish: app.notify_on_command_finish, action: app.notify_on_command_finish_action, after: app.notify_on_command_finish_after },
    "bell" => { features: app.bell_features, path: app.bell_audio_path, volume: app.bell_audio_volume },
    "quick" => {
        position: quick_terminal.position, size: quick_terminal.size, screen: quick_terminal.screen,
        duration: quick_terminal.animation_duration, autohide: quick_terminal.autohide,
        space: quick_terminal.space_behavior, keyboard: quick_terminal.keyboard_interactivity,
    },
    "linux" => {
        cgroup: platform.linux_cgroup, memory_limit: platform.linux_cgroup_memory_limit, process_limit: platform.linux_cgroup_processes_limit,
        hard_fail: platform.linux_cgroup_hard_fail,
    },
    "gtk" => {
        opengl_debug: platform.gtk_opengl_debug, single_instance: platform.gtk_single_instance, titlebar: platform.gtk_titlebar,
        tabs_location: platform.gtk_tabs_location, tabs_inverted: platform.gtk_tabs_inverted,
        hide_maximized: platform.gtk_titlebar_hide_when_maximized, toolbar_style: platform.gtk_toolbar_style,
        titlebar_style: platform.gtk_titlebar_style, wide_tabs: platform.gtk_wide_tabs, horizontal_scroll: platform.gtk_horizontal_tab_scroll,
        css: platform.gtk_custom_css, quick_layer: quick_terminal.gtk_layer, quick_namespace: quick_terminal.gtk_namespace,
    },
    "macos" => {
        fullscreen: platform.macos_non_native_fullscreen, buttons: platform.macos_window_buttons, titlebar_style: platform.macos_titlebar_style,
        proxy_icon: platform.macos_titlebar_proxy_icon, dock_drop: platform.macos_dock_drop_behavior, option_as_alt: platform.macos_option_as_alt,
        shadow: platform.macos_window_shadow, hidden: platform.macos_hidden, secure_input: platform.macos_auto_secure_input,
        secure_indicator: platform.macos_secure_input_indication, applescript: platform.macos_applescript, icon: platform.macos_icon,
        custom_icon: platform.macos_custom_icon, icon_frame: platform.macos_icon_frame, icon_ghost: platform.macos_icon_ghost_color,
        icon_screen: platform.macos_icon_screen_color, shortcuts: platform.macos_shortcuts,
    },
}

pub(crate) fn known(path: &str) -> bool {
    path == "include" || PATHS.contains(&path)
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
                table.insert(&binding_trigger(&trigger, leaf), Item::Value(value));
            }
        }
    }
    let mut table = Table::new();
    visit(&config.keybinds.set, "", &mut table);
    table.sort_values();
    table
}

pub(crate) fn format(config: &Config, defaults: &Config, mode: Mode) -> DocumentMut {
    let mut doc = DocumentMut::new();
    for &path in PATHS {
        if mode == Mode::ChangesOnly && !config.differs(defaults, path) {
            continue;
        }
        let Some(mut value) = config.setting(path) else {
            continue;
        };
        if mode == Mode::ChangesOnly && path == "colors.palette" {
            let palette = &config.colors.palette;
            value = Value::Array(
                value
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| palette.mask.is_set(*i as u8))
                    .map(|(_, v)| v.clone())
                    .collect(),
            );
        }
        let (section, name) = path.rsplit_once('.').unwrap_or(("", path));
        let mut table = doc.as_table_mut();
        for part in section.split('.').filter(|s| !s.is_empty()) {
            table = table
                .entry(part)
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .unwrap();
        }
        table.insert(name, Item::Value(value));
    }
    let mut bindings = keys(config);
    if mode == Mode::ChangesOnly {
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

fn action(value: &Value) -> Result<Action> {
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
    Ok(action)
}

impl Config {
    pub(super) fn set_value(&mut self, path: &str, v: &Value, base: &Path) -> Result<()> {
        use super::{value::Duration, window};
        match path {
            "include" => self
                .includes
                .extend(Vec::<super::path::PathValue>::read(v, base)?),
            "appearance.theme" => {
                self.assign(path, v, base)?;
                self.reset_theme();
            }
            "colors.background" | "colors.foreground" => {
                self.assign(path, v, base)?;
                self.explicit_background |= path == "colors.background";
                self.explicit_foreground |= path == "colors.foreground";
            }
            "ssh.authorization_lifetime" => {
                self.app.ssh_authorization_lifetime = if v.as_str() == Some("never") {
                    None
                } else {
                    let duration = Duration::read(v, base)?;
                    ensure!(
                        duration.as_millis() >= 60_000,
                        "expected at least one minute"
                    );
                    Some(duration)
                }
            }
            "cursor.trail.stationary" if v.is_integer() => {
                self.cursor.trail.stationary = Duration::from_millis(u64::read(v, base)?);
            }
            "zoom.step" => {
                let step = f32::read(v, base)?;
                ensure!((0.05..=4.0).contains(&step), "expected 0.05 to 4");
                self.mouse.scroll_zoom_step = step;
            }
            "pane.swap_duration" | "zoom.duration" => {
                let duration = window::pane_motion_duration(Duration::read(v, base)?);
                if path == "pane.swap_duration" {
                    self.window.pane_swap_duration = duration
                } else {
                    self.window.pane_zoom_duration = duration
                }
            }
            "pane.border.width" => self.background.border_width = u32::read(v, base)?.min(32),
            "pane.float.blur" => self.background.floating_pane_blur = u32::read(v, base)?.min(32),
            "pane.radius" => self.background.pane_corner_radius = f64::read(v, base)?.max(0.0),
            "pane.float.radius" => {
                self.background.floating_pane_corner_radius = f64::read(v, base)?.max(0.0)
            }
            _ => self.assign(path, v, base)?,
        }
        Ok(())
    }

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
            Ok(doc) => self.table(
                doc.as_table(),
                "",
                path.parent().unwrap_or(Path::new(".")),
                &origin,
            ),
            Err(err) => self.push_diagnostic(
                Some(origin(err.span().map_or(0, |s| s.start))),
                "TOML",
                err.message(),
            ),
        }
    }

    fn table(
        &mut self,
        table: &dyn TableLike,
        prefix: &str,
        base: &Path,
        origin: &impl Fn(usize) -> Origin,
    ) {
        for (key, item) in table.iter() {
            let path = if prefix.is_empty() {
                key.into()
            } else {
                format!("{prefix}.{key}")
            };
            let location = || origin(item.span().map_or(0, |s| s.start));
            if prefix != "keys"
                && let Some(child) = item.as_table_like()
            {
                let section = format!("{path}.");
                if path == "keys" || PATHS.iter().any(|name| name.starts_with(&section)) {
                    self.table(child, &path, base, origin);
                } else {
                    self.push_diagnostic(Some(location()), &path, "unknown section");
                }
                continue;
            }
            let result = match item.as_value() {
                Some(value) if prefix == "keys" => {
                    action(value).and_then(|action| Ok(self.keybinds.set.bind(key, action)?))
                }
                Some(value) => self.set_value(&path, value, base),
                None => Err(anyhow::anyhow!("expected a value")),
            };
            if let Err(err) = result {
                self.push_diagnostic(Some(location()), &path, err.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::font::MetricModifier;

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
            [font.adjust]
            cell_width = "-1"
            cell_height = "12.5%"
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
        for mode in [Mode::All, Mode::ChangesOnly] {
            let output = format(&config, &defaults, mode).to_string();
            let mut copy = Config::default();
            copy.load_toml(&output, Path::new("copy.toml"));
            copy.finalize();
            assert!(copy.diagnostics().is_empty(), "{:?}", copy.diagnostics());
            assert_eq!(keys(&copy).to_string(), keys(&config).to_string());
            assert_eq!(copy.font.family, ["First", "Second"]);
            assert_eq!(copy.font.size, 15.0);
            assert_eq!(
                copy.font.adjust_cell_width,
                Some(MetricModifier::Absolute(-1))
            );
            assert_eq!(
                copy.font.adjust_cell_height,
                Some(MetricModifier::Percent(1.125))
            );
            for &path in PATHS {
                assert_eq!(
                    copy.setting(path).map(|v| v.to_string()),
                    config.setting(path).map(|v| v.to_string()),
                    "{path}"
                );
            }
        }
    }

    #[test]
    fn rejects_flat_fields_bad_types_and_duplicate_keys() {
        for source in [
            "font-size = 12",
            "font.size = '12'",
            "font.adjust.cell_width = '1px'",
            "font.adjust.cell_height = 'nan%'",
            "font.ligatures = 1",
            "font.family = [true]",
            "cursor.trail.decay = [0.1]",
            "zoom.step = 0",
            "ssh.authorization_lifetime = '2s'",
            "pane.radius = inf",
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
    fn cli_and_files_share_the_same_typed_fields() {
        let mut config = Config::default();
        config.load_cli_args([
            "--font.size=15",
            "--font.ligatures",
            "--pane.float.opacity=0.25",
            "--window.corners=round",
        ]);
        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        assert_eq!(config.font.size, 15.0);
        assert!(config.font.ligatures);
        assert_eq!(config.background.floating_pane_opacity, Some(0.25));
        assert_eq!(config.window.corners.as_str(), "round");
        for key in [
            "font-size",
            "pane:float-opacity",
            "floating-pane-opacity",
            "scrollback-limit",
        ] {
            config.apply_cli_arg(&format!("--{key}=10"));
        }
        assert_eq!(config.diagnostics().len(), 4);
        assert_eq!(config.font.size, 15.0);
    }

    #[test]
    fn switching_themes_preserves_explicit_colors_and_replaces_only_inherited_colors() {
        use super::super::{Color, conditional};
        let dir = tempfile::tempdir().unwrap();
        let light = dir.path().join("light");
        let dark = dir.path().join("dark");
        std::fs::write(
            &light,
            "background = #ffffff\ncursor-color = #123456\npalette = 0=#ffffff\nfont-size = 33\n",
        )
        .unwrap();
        std::fs::write(
            &dark,
            "background = #000000\npalette = 0=#000000\npalette = 1=#000011\n",
        )
        .unwrap();
        let mut config = Config::default();
        config.conditional_state.theme = conditional::Theme::Light;
        config.load_str(&format!("appearance.theme = 'light:{},dark:{}'\ncolors.background = '#282c34'\ncolors.palette = ['0=#998877']",light.display(),dark.display()),None);
        config.finalize();
        assert!(
            config.diagnostics().is_empty(),
            "{:?}",
            config.diagnostics()
        );
        assert!(config.colors.cursor_color.is_some());
        assert_eq!(config.font.size, Config::default().font.size);
        let dark = config
            .change_conditional_state(conditional::State {
                theme: conditional::Theme::Dark,
                ..config.conditional_state()
            })
            .unwrap();
        for cfg in [&config, &dark] {
            assert_eq!(cfg.colors.background, Color::from_u32(0x282c34));
            assert_eq!(cfg.colors.palette.colors[0], Color::from_u32(0x998877));
        }
        assert!(dark.colors.cursor_color.is_none());
        assert_eq!(dark.colors.palette.colors[1], Color::from_u32(0x11));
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
        assert_eq!(config.font.family, ["First", "Second"]);
        assert!(config.format_config().contains("#123456"));
    }
}
