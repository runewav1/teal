//! Configuration formatter.
//!
//! This backs `+show-config` and `+list-keybinds`. It is an incremental port of
//! `src/config/formatter.zig` and `src/config/formatter_file.zig`: every public
//! field on [`Config`] is emitted as a `key = value` line in a stable order.
//!
//! [`Mode::All`] emits every field, including defaults and unset optional
//! fields as `key =`. [`Mode::ChangesOnly`] compares the effective config with
//! [`Config::default`] after finalization and emits only fields whose formatted
//! value differs. This mirrors `FileFormatter.changed` in upstream.
//!
//! # Divergence from Ghostty
//!
//! - Formatting is hand-written per key instead of using a generic entry
//!   formatter. Every newly ported key must be added here.
//! - In changes-only mode, palette output is filtered to the indexes the user
//!   changed rather than repeating all 256 entries when any palette entry
//!   differs. All mode emits the full palette, matching upstream.
//! - Keybinding flags are emitted as `all:`, `global:`, `unconsumed:`, `local:`, and
//!   `performable:` prefixes. Only single-action leaf bindings are
//!   representable; leader sequences and chained actions are omitted.
//! - Documentation output (`+show-config --docs`) is not ported.
//! - Plain strings are wrapped in quotes only when trimming would change them;
//!   backslashes and quotes are preserved because the config line parser does
//!   not decode escapes. Paths, commands, and environment values are written
//!   without quoting, which keeps Windows paths intact.

use std::collections::HashMap;
use std::fmt::Write;

use super::app::{Command, WorkingDirectory};
use super::codepoint_map::{CodepointRange, CodepointReplacement};
use super::color::{BoldColor, BorderColor, Color, TerminalColor};
use super::font::{FontSyntheticStyle, MetricModifier};
use super::path::PathValue;
use super::platform::ColorList;
use super::quick_terminal::QuickTerminalSize;
use super::window::{
    BackgroundBlur, PaddingBalance, PaddingColor, WindowDecoration, WindowSaveState, WindowTheme,
};
use super::{Config, CursorStyle};
use crate::input::binding::{Leaf, Trigger};

/// Which fields the formatter emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Emit only fields whose formatted value differs from the defaults.
    ChangesOnly,
    /// Emit every field, including defaults and unset optionals.
    All,
}

/// Format the effective configuration, changes only.
///
/// This is the compatibility wrapper around [`format_with`]. It builds and
/// finalizes a default config for comparison.
#[must_use]
pub fn format(config: &Config) -> String {
    let mut defaults = Config::default();
    defaults.finalize();
    format_with(config, &defaults, Mode::ChangesOnly)
}

/// Format `config` against `defaults` in the requested mode.
///
/// `defaults` should already be finalized. [`+show-config`](crate::cli) passes
/// `Config::default()` after `finalize()` so clamping does not make every
/// value look changed.
#[must_use]
pub fn format_with(config: &Config, defaults: &Config, mode: Mode) -> String {
    let all = write_all(config);
    if mode == Mode::All {
        return all;
    }

    changes_only(&all, &write_all(defaults), config, defaults)
}

/// Format every field without comparing against defaults.
///
/// This is convenient for commands that need effective values rather than a
/// diff, such as `+explain-config` and `+list-keybinds`.
#[must_use]
pub fn format_all(config: &Config) -> String {
    write_all(config)
}

fn changes_only(all: &str, defaults: &str, config: &Config, defaults_config: &Config) -> String {
    let default_groups: HashMap<&str, Vec<&str>> = group_lines(defaults).into_iter().collect();
    let default_palette: HashMap<u8, &str> = default_groups
        .get("palette")
        .into_iter()
        .flat_map(|lines| lines.iter())
        .filter_map(|line| palette_index(line).map(|index| (index, *line)))
        .collect();

    let mut out = String::new();

    for (key, lines) in group_lines(all) {
        if key == "palette" {
            let mask_changed = config.colors.palette.mask != defaults_config.colors.palette.mask;
            let lines_changed = default_groups.get(key) != Some(&lines);
            if !mask_changed && !lines_changed {
                continue;
            }

            // Emit the entries that differ instead of repeating all 256
            // entries whenever one palette index changed.
            for line in lines {
                let Some(index) = palette_index(line) else {
                    push_line(&mut out, line);
                    continue;
                };
                if config.colors.palette.mask.is_set(index)
                    || default_palette.get(&index) != Some(&line)
                {
                    push_line(&mut out, line);
                }
            }
            continue;
        }

        if default_groups.get(key) == Some(&lines) {
            continue;
        }

        for line in lines {
            push_line(&mut out, line);
        }
    }

    out
}

fn group_lines(text: &str) -> Vec<(&str, Vec<&str>)> {
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();

    for line in text.lines() {
        let key = line_key(line);
        match groups.last_mut() {
            Some((last_key, lines)) if *last_key == key => lines.push(line),
            _ => groups.push((key, vec![line])),
        }
    }

    groups
}

fn line_key(line: &str) -> &str {
    match line.split_once(" = ") {
        Some((key, _)) => key,
        None => line.strip_suffix(" =").unwrap_or(line),
    }
}

fn palette_index(line: &str) -> Option<u8> {
    let rest = line.strip_prefix("palette = ")?;
    let (index, _) = rest.split_once('=')?;
    index.parse().ok()
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

fn write_duration(out: &mut String, key: &str, duration: super::value::Duration) {
    if duration.duration == 0 {
        writeln!(out, "{key} = 0").ok();
    } else {
        writeln!(out, "{key} = {duration}").ok();
    }
}

/// Write every public field, using an empty value for unset optionals.
fn write_all(config: &Config) -> String {
    let mut out = String::new();

    // ---- Colors -----------------------------------------------------------
    writeln!(out, "background = {}", hex(config.colors.background)).ok();
    writeln!(out, "foreground = {}", hex(config.colors.foreground)).ok();
    writeln!(out, "faint-opacity = {}", config.faint_opacity).ok();
    if let Some(color) = config.colors.cursor_color {
        writeln!(out, "cursor-color = {}", terminal_color(color)).ok();
    } else {
        writeln!(out, "cursor-color =").ok();
    }
    if let Some(color) = config.colors.cursor_text {
        writeln!(out, "cursor-text = {}", terminal_color(color)).ok();
    } else {
        writeln!(out, "cursor-text =").ok();
    }
    if let Some(color) = config.colors.selection_background {
        writeln!(out, "selection-background = {}", terminal_color(color)).ok();
    } else {
        writeln!(out, "selection-background =").ok();
    }
    if let Some(color) = config.colors.selection_foreground {
        writeln!(out, "selection-foreground = {}", terminal_color(color)).ok();
    } else {
        writeln!(out, "selection-foreground =").ok();
    }
    if let Some(color) = config.colors.bold_color {
        let value = match color {
            BoldColor::Bright => "bright".to_owned(),
            BoldColor::Rgb(rgb) => hex(rgb),
        };
        writeln!(out, "bold-color = {value}").ok();
    } else {
        writeln!(out, "bold-color =").ok();
    }
    for (index, color) in config.colors.palette.colors.iter().enumerate() {
        writeln!(out, "palette = {index}={}", hex(*color)).ok();
    }
    writeln!(out, "palette-generate = {}", config.palette_generate).ok();
    writeln!(out, "palette-harmonious = {}", config.palette_harmonious).ok();

    // ---- Font -------------------------------------------------------------
    for family in &config.font.family.0 {
        writeln!(out, "font-family = {}", quote(family)).ok();
    }
    for family in &config.font.family_bold.0 {
        writeln!(out, "font-family-bold = {}", quote(family)).ok();
    }
    for family in &config.font.family_italic.0 {
        writeln!(out, "font-family-italic = {}", quote(family)).ok();
    }
    for family in &config.font.family_bold_italic.0 {
        writeln!(out, "font-family-bold-italic = {}", quote(family)).ok();
    }
    writeln!(out, "font-style = {}", config.font.style).ok();
    writeln!(out, "font-style-bold = {}", config.font.style_bold).ok();
    writeln!(out, "font-style-italic = {}", config.font.style_italic).ok();
    writeln!(
        out,
        "font-style-bold-italic = {}",
        config.font.style_bold_italic
    )
    .ok();
    writeln!(out, "font-size = {}", config.font.size).ok();
    writeln!(out, "font-ligatures = {}", config.font.ligatures).ok();
    for feature in &config.font.feature.0 {
        writeln!(out, "font-feature = {}", quote(feature)).ok();
    }
    for variation in &config.font.variation {
        writeln!(
            out,
            "font-variation = {}={}",
            variation_id(variation.id),
            variation.value
        )
        .ok();
    }
    for variation in &config.font.variation_bold {
        writeln!(
            out,
            "font-variation-bold = {}={}",
            variation_id(variation.id),
            variation.value
        )
        .ok();
    }
    for variation in &config.font.variation_italic {
        writeln!(
            out,
            "font-variation-italic = {}={}",
            variation_id(variation.id),
            variation.value
        )
        .ok();
    }
    for variation in &config.font.variation_bold_italic {
        writeln!(
            out,
            "font-variation-bold-italic = {}={}",
            variation_id(variation.id),
            variation.value
        )
        .ok();
    }
    writeln!(
        out,
        "font-synthetic-style = {}",
        synthetic_style(config.font.synthetic_style)
    )
    .ok();
    writeln!(out, "font-thicken = {}", config.font.thicken).ok();
    writeln!(
        out,
        "font-thicken-strength = {}",
        config.font.thicken_strength
    )
    .ok();
    optional_metric(&mut out, "adjust-cell-width", config.font.adjust_cell_width);
    optional_metric(
        &mut out,
        "adjust-cell-height",
        config.font.adjust_cell_height,
    );
    optional_metric(
        &mut out,
        "adjust-font-baseline",
        config.font.adjust_font_baseline,
    );
    optional_metric(
        &mut out,
        "adjust-underline-position",
        config.font.adjust_underline_position,
    );
    optional_metric(
        &mut out,
        "adjust-underline-thickness",
        config.font.adjust_underline_thickness,
    );
    optional_metric(
        &mut out,
        "adjust-strikethrough-position",
        config.font.adjust_strikethrough_position,
    );
    optional_metric(
        &mut out,
        "adjust-strikethrough-thickness",
        config.font.adjust_strikethrough_thickness,
    );
    optional_metric(
        &mut out,
        "adjust-overline-position",
        config.font.adjust_overline_position,
    );
    optional_metric(
        &mut out,
        "adjust-overline-thickness",
        config.font.adjust_overline_thickness,
    );
    optional_metric(
        &mut out,
        "adjust-cursor-thickness",
        config.font.adjust_cursor_thickness,
    );
    optional_metric(
        &mut out,
        "adjust-cursor-height",
        config.font.adjust_cursor_height,
    );
    optional_metric(
        &mut out,
        "adjust-box-thickness",
        config.font.adjust_box_thickness,
    );
    optional_metric(
        &mut out,
        "adjust-icon-height",
        config.font.adjust_icon_height,
    );
    for entry in &config.font.codepoint_map.entries {
        writeln!(
            out,
            "font-codepoint-map = {}={}",
            codepoint_range(entry.range),
            entry.family
        )
        .ok();
    }
    for entry in &config.font.clipboard_codepoint_map.entries {
        let replacement = match &entry.replacement {
            CodepointReplacement::Codepoint(codepoint) => format!("U+{codepoint:04X}"),
            CodepointReplacement::Text(text) => text.clone(),
        };
        writeln!(
            out,
            "clipboard-codepoint-map = {}={}",
            codepoint_range(entry.range),
            replacement
        )
        .ok();
    }
    writeln!(
        out,
        "font-shaping-break = {}",
        flags(&[("cursor", config.font.shaping_break.cursor)])
    )
    .ok();
    writeln!(out, "alpha-blending = {}", config.font.alpha_blending).ok();
    writeln!(
        out,
        "grapheme-width-method = {}",
        config.font.grapheme_width_method
    )
    .ok();
    writeln!(
        out,
        "freetype-load-flags = {}",
        flags(&[
            ("hinting", config.font.freetype_load_flags.hinting),
            (
                "force-autohint",
                config.font.freetype_load_flags.force_autohint
            ),
            ("monochrome", config.font.freetype_load_flags.monochrome),
            ("autohint", config.font.freetype_load_flags.autohint),
            ("light", config.font.freetype_load_flags.light),
        ])
    )
    .ok();

    // ---- Window -----------------------------------------------------------
    if let Some(title) = &config.window.title {
        writeln!(out, "title = {}", quote(title)).ok();
    } else {
        writeln!(out, "title =").ok();
    }
    writeln!(out, "window-width = {}", config.window.width).ok();
    writeln!(out, "window-height = {}", config.window.height).ok();
    writeln!(
        out,
        "window-padding-x = {}",
        padding(
            config.window.padding_x.top_left,
            config.window.padding_x.bottom_right
        )
    )
    .ok();
    writeln!(
        out,
        "window-padding-y = {}",
        padding(
            config.window.padding_y.top_left,
            config.window.padding_y.bottom_right
        )
    )
    .ok();
    writeln!(
        out,
        "window-padding-balance = {}",
        padding_balance(config.window.padding_balance)
    )
    .ok();
    writeln!(
        out,
        "window-padding-color = {}",
        padding_color(config.window.padding_color)
    )
    .ok();
    writeln!(
        out,
        "window-decoration = {}",
        decoration(config.window.decorations)
    )
    .ok();
    writeln!(out, "window-shadow = {}", config.window.shadow).ok();
    writeln!(out, "window-corners = {}", config.window.corners.as_str()).ok();
    writeln!(out, "window-theme = {}", window_theme(config.window.theme)).ok();
    writeln!(
        out,
        "window-save-state = {}",
        save_state(config.window.save_state)
    )
    .ok();
    writeln!(
        out,
        "window-inherit-font-size = {}",
        config.window.inherit_font_size
    )
    .ok();
    writeln!(
        out,
        "window-inherit-working-directory = {}",
        config.window.inherit_working_directory
    )
    .ok();
    writeln!(
        out,
        "tab-inherit-working-directory = {}",
        config.window.tab_inherit_working_directory
    )
    .ok();
    writeln!(
        out,
        "split-inherit-working-directory = {}",
        config.window.split_inherit_working_directory
    )
    .ok();
    writeln!(out, "window-vsync = {}", config.window.vsync).ok();
    if let Some(family) = &config.window.title_font_family {
        writeln!(out, "window-title-font-family = {}", quote(family)).ok();
    } else {
        writeln!(out, "window-title-font-family =").ok();
    }
    writeln!(out, "window-subtitle = {}", config.window.subtitle).ok();
    writeln!(out, "window-colorspace = {}", config.window.colorspace).ok();
    if let Some(x) = config.window.position_x {
        writeln!(out, "window-position-x = {x}").ok();
    } else {
        writeln!(out, "window-position-x =").ok();
    }
    if let Some(y) = config.window.position_y {
        writeln!(out, "window-position-y = {y}").ok();
    } else {
        writeln!(out, "window-position-y =").ok();
    }
    writeln!(out, "window-step-resize = {}", config.window.step_resize).ok();
    writeln!(
        out,
        "window-new-tab-position = {}",
        config.window.new_tab_position
    )
    .ok();
    writeln!(out, "window-show-tab-bar = {}", config.window.show_tab_bar).ok();
    if let Some(color) = config.window.titlebar_background {
        writeln!(out, "window-titlebar-background = {}", hex(color)).ok();
    } else {
        writeln!(out, "window-titlebar-background =").ok();
    }
    if let Some(color) = config.window.titlebar_foreground {
        writeln!(out, "window-titlebar-foreground = {}", hex(color)).ok();
    } else {
        writeln!(out, "window-titlebar-foreground =").ok();
    }
    writeln!(out, "drag-handle = {}", config.window.drag_handle).ok();
    writeln!(out, "resize-overlay = {}", config.window.resize_overlay).ok();
    writeln!(
        out,
        "resize-overlay-position = {}",
        config.window.resize_overlay_position
    )
    .ok();
    writeln!(
        out,
        "resize-overlay-duration = {}",
        config.window.resize_overlay_duration
    )
    .ok();
    writeln!(out, "maximize = {}", config.window.maximize).ok();
    writeln!(out, "fullscreen = {}", config.window.fullscreen).ok();

    // ---- Panes ------------------------------------------------------------
    writeln!(out, "pane:gap = {}", config.background.pane_gap).ok();
    if let Some(gap) = config.background.pane_outer_gap {
        writeln!(out, "pane:outer-gap = {gap}").ok();
    } else {
        writeln!(out, "pane:outer-gap =").ok();
    }
    writeln!(
        out,
        "pane:border-width = {}",
        config.background.border_width
    )
    .ok();
    for (key, color) in [
        ("pane:border-color", config.background.border_color),
        (
            "pane:focus-border-color",
            config.background.focus_border_color,
        ),
    ] {
        match color {
            Some(BorderColor::Rgb(color)) => writeln!(out, "{key} = {}", hex(color)),
            Some(BorderColor::Theme) => writeln!(out, "{key} = theme"),
            None => writeln!(out, "{key} ="),
        }
        .ok();
    }
    writeln!(
        out,
        "pane:corner-radius = {}",
        config.background.pane_corner_radius
    )
    .ok();
    writeln!(
        out,
        "pane:focus-follows-mouse = {}",
        config.window.focus_follows_mouse
    )
    .ok();
    if let Some(opacity) = config.background.floating_pane_opacity {
        writeln!(out, "pane:float-opacity = {opacity}").ok();
    } else {
        writeln!(out, "pane:float-opacity =").ok();
    }
    writeln!(
        out,
        "pane:float-blur = {}",
        config.background.floating_pane_blur
    )
    .ok();
    writeln!(
        out,
        "pane:float-corner-radius = {}",
        config.background.floating_pane_corner_radius
    )
    .ok();
    writeln!(
        out,
        "pane:animation-speed = {}",
        config.window.pane_animation_speed
    )
    .ok();
    write_duration(
        &mut out,
        "pane:swap-duration",
        config.window.pane_swap_duration,
    );
    writeln!(
        out,
        "pane:unfocused-opacity = {}",
        config.background.unfocused_split_opacity
    )
    .ok();
    if let Some(color) = config.background.unfocused_split_fill {
        writeln!(out, "pane:unfocused-fill = {}", hex(color)).ok();
    } else {
        writeln!(out, "pane:unfocused-fill =").ok();
    }
    if let Some(color) = config.background.split_divider_color {
        writeln!(out, "pane:divider-color = {}", hex(color)).ok();
    } else {
        writeln!(out, "pane:divider-color =").ok();
    }
    writeln!(
        out,
        "pane:preserve-zoom = {}",
        flags(&[(
            "navigation",
            config.background.split_preserve_zoom.navigation
        )])
    )
    .ok();

    // ---- Zoom -------------------------------------------------------------
    writeln!(out, "zoom:scroll-to-zoom = {}", config.mouse.scroll_to_zoom).ok();
    writeln!(out, "zoom:step = {}", config.mouse.scroll_zoom_step).ok();
    write_duration(&mut out, "zoom:duration", config.window.pane_zoom_duration);

    // ---- Terminal ---------------------------------------------------------
    writeln!(
        out,
        "scrollback-limit-bytes = {}",
        config.terminal.scrollback_limit_bytes
    )
    .ok();
    writeln!(
        out,
        "scrollback-limit-lines = {}",
        config.terminal.scrollback_limit_lines
    )
    .ok();
    writeln!(
        out,
        "scrollback-compression = {}",
        config.terminal.scrollback_compression
    )
    .ok();
    writeln!(out, "scrollbar = {}", config.terminal.scrollbar).ok();
    writeln!(
        out,
        "scroll-to-bottom = {}",
        flags(&[
            ("keystroke", config.terminal.scroll_to_bottom.keystroke),
            ("output", config.terminal.scroll_to_bottom.output),
        ])
    )
    .ok();
    writeln!(out, "clipboard-read = {}", config.terminal.clipboard_read).ok();
    writeln!(out, "clipboard-write = {}", config.terminal.clipboard_write).ok();
    writeln!(
        out,
        "clipboard-write-limit-bytes = {}",
        config.terminal.clipboard_write_limit_bytes
    )
    .ok();
    writeln!(
        out,
        "clipboard-trim-trailing-spaces = {}",
        config.terminal.clipboard_trim_trailing_spaces
    )
    .ok();
    writeln!(
        out,
        "clipboard-paste-protection = {}",
        config.terminal.clipboard_paste_protection
    )
    .ok();
    writeln!(
        out,
        "clipboard-paste-bracketed-safe = {}",
        config.terminal.clipboard_paste_bracketed_safe
    )
    .ok();
    writeln!(out, "copy-on-select = {}", config.terminal.copy_on_select).ok();
    writeln!(
        out,
        "right-click-action = {}",
        config.terminal.right_click_action
    )
    .ok();
    writeln!(
        out,
        "middle-click-action = {}",
        config.terminal.middle_click_action
    )
    .ok();
    writeln!(
        out,
        "click-repeat-interval = {}",
        config.terminal.click_repeat_interval
    )
    .ok();
    writeln!(
        out,
        "mouse-shift-capture = {}",
        config.terminal.mouse_shift_capture
    )
    .ok();
    writeln!(out, "mouse-reporting = {}", config.terminal.mouse_reporting).ok();
    writeln!(out, "image-click = {}", config.terminal.image_click).ok();
    writeln!(
        out,
        "selection-clear-on-typing = {}",
        config.terminal.selection_clear_on_typing
    )
    .ok();
    writeln!(
        out,
        "selection-clear-on-copy = {}",
        config.terminal.selection_clear_on_copy
    )
    .ok();
    writeln!(
        out,
        "selection-word-chars = \"{}\"",
        string_literal(&config.terminal.selection_word_chars.codepoints)
    )
    .ok();
    writeln!(
        out,
        "minimum-contrast = {}",
        config.terminal.minimum_contrast
    )
    .ok();
    writeln!(
        out,
        "search-foreground = {}",
        terminal_color(config.terminal.search_foreground)
    )
    .ok();
    writeln!(
        out,
        "search-background = {}",
        terminal_color(config.terminal.search_background)
    )
    .ok();
    writeln!(
        out,
        "search-selected-foreground = {}",
        terminal_color(config.terminal.search_selected_foreground)
    )
    .ok();
    writeln!(
        out,
        "search-selected-background = {}",
        terminal_color(config.terminal.search_selected_background)
    )
    .ok();
    writeln!(
        out,
        "osc-color-report-format = {}",
        config.terminal.osc_color_report_format
    )
    .ok();
    writeln!(out, "title-report = {}", config.terminal.title_report).ok();
    writeln!(
        out,
        "image-storage-limit = {}",
        config.terminal.image_storage_limit
    )
    .ok();
    writeln!(
        out,
        "abnormal-command-exit-runtime = {}",
        config.terminal.abnormal_command_exit_runtime
    )
    .ok();
    writeln!(
        out,
        "wait-after-command = {}",
        config.terminal.wait_after_command
    )
    .ok();
    writeln!(
        out,
        "desktop-notifications = {}",
        config.terminal.desktop_notifications
    )
    .ok();
    writeln!(out, "progress-style = {}", config.terminal.progress_style).ok();
    writeln!(out, "vt-kam-allowed = {}", config.terminal.vt_kam_allowed).ok();
    writeln!(
        out,
        "vt-window-resize-allowed = {}",
        config.terminal.vt_window_resize_allowed
    )
    .ok();
    writeln!(
        out,
        "vt-xt-checksum-report = {}",
        config.terminal.vt_xt_checksum_report
    )
    .ok();
    writeln!(
        out,
        "vt-xt-checksum-extension = {}",
        flags(&[
            ("negate", config.terminal.vt_xt_checksum_extension.negate),
            (
                "attributes",
                config.terminal.vt_xt_checksum_extension.attributes
            ),
            ("trim", config.terminal.vt_xt_checksum_extension.trim),
            ("undrawn", config.terminal.vt_xt_checksum_extension.undrawn),
            ("full", config.terminal.vt_xt_checksum_extension.full),
        ])
    )
    .ok();
    writeln!(out, "term = {}", config.terminal.term).ok();
    writeln!(
        out,
        "enquiry-response = {}",
        config.terminal.enquiry_response
    )
    .ok();

    // ---- Background -------------------------------------------------------
    writeln!(out, "background-opacity = {}", config.background_opacity).ok();
    writeln!(
        out,
        "background-blur = {}",
        background_blur(config.background_blur)
    )
    .ok();
    writeln!(
        out,
        "background-blur-unfocused = {}",
        config.background_blur_unfocused
    )
    .ok();
    if let Some(image) = &config.background.image {
        writeln!(out, "background-image = {}", path_value(image)).ok();
    } else {
        writeln!(out, "background-image =").ok();
    }
    writeln!(
        out,
        "background-image-opacity = {}",
        config.background.image_opacity
    )
    .ok();
    writeln!(
        out,
        "background-image-position = {}",
        config.background.image_position
    )
    .ok();
    writeln!(
        out,
        "background-image-fit = {}",
        config.background.image_fit
    )
    .ok();
    writeln!(
        out,
        "background-image-repeat = {}",
        config.background.image_repeat
    )
    .ok();
    writeln!(
        out,
        "background-opacity-cells = {}",
        config.background.opacity_cells
    )
    .ok();

    // ---- Quick terminal ---------------------------------------------------
    writeln!(
        out,
        "quick-terminal-position = {}",
        config.quick_terminal.position
    )
    .ok();
    if let Some(size) = quick_terminal_size(&config.quick_terminal.size) {
        writeln!(out, "quick-terminal-size = {size}").ok();
    } else {
        writeln!(out, "quick-terminal-size =").ok();
    }
    writeln!(
        out,
        "gtk-quick-terminal-layer = {}",
        config.quick_terminal.gtk_layer
    )
    .ok();
    writeln!(
        out,
        "gtk-quick-terminal-namespace = {}",
        config.quick_terminal.gtk_namespace
    )
    .ok();
    writeln!(
        out,
        "quick-terminal-screen = {}",
        config.quick_terminal.screen
    )
    .ok();
    writeln!(
        out,
        "quick-terminal-animation-duration = {}",
        config.quick_terminal.animation_duration
    )
    .ok();
    writeln!(
        out,
        "quick-terminal-autohide = {}",
        config.quick_terminal.autohide
    )
    .ok();
    writeln!(
        out,
        "quick-terminal-space-behavior = {}",
        config.quick_terminal.space_behavior
    )
    .ok();
    writeln!(
        out,
        "quick-terminal-keyboard-interactivity = {}",
        config.quick_terminal.keyboard_interactivity
    )
    .ok();

    // ---- Application ------------------------------------------------------
    if let Some(language) = &config.app.language {
        writeln!(out, "language = {}", quote(language)).ok();
    } else {
        writeln!(out, "language =").ok();
    }
    if let Some(class) = &config.app.class {
        writeln!(out, "class = {}", quote(class)).ok();
    } else {
        writeln!(out, "class =").ok();
    }
    if let Some(name) = &config.app.x11_instance_name {
        writeln!(out, "x11-instance-name = {}", quote(name)).ok();
    } else {
        writeln!(out, "x11-instance-name =").ok();
    }
    if let Some(directory) = &config.app.working_directory {
        writeln!(out, "working-directory = {}", working_directory(directory)).ok();
    } else {
        writeln!(out, "working-directory =").ok();
    }
    if let Some(command) = &config.app.command {
        writeln!(out, "command = {}", command_value(command)).ok();
    } else {
        writeln!(out, "command =").ok();
    }
    if let Some(command) = &config.app.initial_command {
        writeln!(out, "initial-command = {}", command_value(command)).ok();
    } else {
        writeln!(out, "initial-command =").ok();
    }
    if let Some(editor) = &config.app.editor {
        writeln!(out, "editor = {editor}").ok();
    } else {
        writeln!(out, "editor =").ok();
    }
    for (key, value) in config.app.env.iter() {
        writeln!(out, "env = {key}={value}").ok();
    }
    writeln!(
        out,
        "notify-on-command-finish = {}",
        config.app.notify_on_command_finish
    )
    .ok();
    writeln!(
        out,
        "notify-on-command-finish-action = {}",
        flags(&[
            ("bell", config.app.notify_on_command_finish_action.bell),
            ("notify", config.app.notify_on_command_finish_action.notify),
        ])
    )
    .ok();
    writeln!(
        out,
        "notify-on-command-finish-after = {}",
        config.app.notify_on_command_finish_after
    )
    .ok();
    writeln!(
        out,
        "bell-features = {}",
        flags(&[
            ("system", config.app.bell_features.system),
            ("audio", config.app.bell_features.audio),
            ("attention", config.app.bell_features.attention),
            ("title", config.app.bell_features.title),
            ("border", config.app.bell_features.border),
        ])
    )
    .ok();
    if let Some(path) = &config.app.bell_audio_path {
        writeln!(out, "bell-audio-path = {}", path_value(path)).ok();
    } else {
        writeln!(out, "bell-audio-path =").ok();
    }
    writeln!(out, "bell-audio-volume = {}", config.app.bell_audio_volume).ok();
    writeln!(
        out,
        "app-notifications = {}",
        flags(&[
            (
                "clipboard-copy",
                config.app.app_notifications.clipboard_copy
            ),
            ("config-reload", config.app.app_notifications.config_reload),
        ])
    )
    .ok();
    for shader in &config.app.custom_shader {
        writeln!(out, "custom-shader = {}", path_value(shader)).ok();
    }
    writeln!(
        out,
        "custom-shader-animation = {}",
        config.app.custom_shader_animation
    )
    .ok();
    if let Some(update) = config.app.auto_update {
        writeln!(out, "auto-update = {update}").ok();
    } else {
        writeln!(out, "auto-update =").ok();
    }
    if let Some(channel) = config.app.auto_update_channel {
        writeln!(out, "auto-update-channel = {channel}").ok();
    } else {
        writeln!(out, "auto-update-channel =").ok();
    }
    writeln!(out, "ssh-auth = {}", config.app.ssh_auth).ok();
    writeln!(out, "ssh-backend = {}", config.app.ssh_backend).ok();
    match config.app.ssh_authorization_lifetime {
        Some(duration) => writeln!(out, "ssh-authorization-lifetime = {duration}"),
        None => writeln!(out, "ssh-authorization-lifetime = never"),
    }
    .ok();
    writeln!(out, "shell-integration = {}", config.app.shell_integration).ok();
    writeln!(
        out,
        "shell-integration-features = {}",
        flags(&[
            ("cursor", config.app.shell_integration_features.cursor),
            ("sudo", config.app.shell_integration_features.sudo),
            ("title", config.app.shell_integration_features.title),
            ("ssh-env", config.app.shell_integration_features.ssh_env),
            (
                "ssh-terminfo",
                config.app.shell_integration_features.ssh_terminfo
            ),
            ("path", config.app.shell_integration_features.path),
        ])
    )
    .ok();
    writeln!(
        out,
        "config-default-files = {}",
        config.app.config_default_files
    )
    .ok();
    writeln!(
        out,
        "confirm-close-surface = {}",
        config.app.confirm_close_surface
    )
    .ok();
    writeln!(
        out,
        "quit-after-last-window-closed = {}",
        config.app.quit_after_last_window_closed
    )
    .ok();
    if let Some(delay) = config.app.quit_after_last_window_closed_delay {
        writeln!(out, "quit-after-last-window-closed-delay = {delay}").ok();
    } else {
        writeln!(out, "quit-after-last-window-closed-delay =").ok();
    }
    writeln!(out, "initial-window = {}", config.app.initial_window).ok();
    writeln!(out, "undo-timeout = {}", config.app.undo_timeout).ok();

    // ---- Platform ---------------------------------------------------------
    writeln!(
        out,
        "macos-non-native-fullscreen = {}",
        config.platform.macos_non_native_fullscreen
    )
    .ok();
    writeln!(
        out,
        "macos-window-buttons = {}",
        config.platform.macos_window_buttons
    )
    .ok();
    writeln!(
        out,
        "macos-titlebar-style = {}",
        config.platform.macos_titlebar_style
    )
    .ok();
    writeln!(
        out,
        "macos-titlebar-proxy-icon = {}",
        config.platform.macos_titlebar_proxy_icon
    )
    .ok();
    writeln!(
        out,
        "macos-dock-drop-behavior = {}",
        config.platform.macos_dock_drop_behavior
    )
    .ok();
    if let Some(option_as_alt) = config.platform.macos_option_as_alt {
        writeln!(out, "macos-option-as-alt = {option_as_alt}").ok();
    } else {
        writeln!(out, "macos-option-as-alt =").ok();
    }
    writeln!(
        out,
        "macos-window-shadow = {}",
        config.platform.macos_window_shadow
    )
    .ok();
    writeln!(out, "macos-hidden = {}", config.platform.macos_hidden).ok();
    writeln!(
        out,
        "macos-auto-secure-input = {}",
        config.platform.macos_auto_secure_input
    )
    .ok();
    writeln!(
        out,
        "macos-secure-input-indication = {}",
        config.platform.macos_secure_input_indication
    )
    .ok();
    writeln!(
        out,
        "macos-applescript = {}",
        config.platform.macos_applescript
    )
    .ok();
    writeln!(out, "macos-icon = {}", config.platform.macos_icon).ok();
    if let Some(icon) = &config.platform.macos_custom_icon {
        writeln!(out, "macos-custom-icon = {}", quote(icon)).ok();
    } else {
        writeln!(out, "macos-custom-icon =").ok();
    }
    writeln!(
        out,
        "macos-icon-frame = {}",
        config.platform.macos_icon_frame
    )
    .ok();
    if let Some(color) = config.platform.macos_icon_ghost_color {
        writeln!(out, "macos-icon-ghost-color = {}", hex(color)).ok();
    } else {
        writeln!(out, "macos-icon-ghost-color =").ok();
    }
    if let Some(colors) = &config.platform.macos_icon_screen_color {
        writeln!(out, "macos-icon-screen-color = {}", color_list(colors)).ok();
    } else {
        writeln!(out, "macos-icon-screen-color =").ok();
    }
    writeln!(out, "macos-shortcuts = {}", config.platform.macos_shortcuts).ok();
    writeln!(out, "linux-cgroup = {}", config.platform.linux_cgroup).ok();
    if let Some(limit) = config.platform.linux_cgroup_memory_limit {
        writeln!(out, "linux-cgroup-memory-limit = {limit}").ok();
    } else {
        writeln!(out, "linux-cgroup-memory-limit =").ok();
    }
    if let Some(limit) = config.platform.linux_cgroup_processes_limit {
        writeln!(out, "linux-cgroup-processes-limit = {limit}").ok();
    } else {
        writeln!(out, "linux-cgroup-processes-limit =").ok();
    }
    writeln!(
        out,
        "linux-cgroup-hard-fail = {}",
        config.platform.linux_cgroup_hard_fail
    )
    .ok();
    writeln!(
        out,
        "gtk-opengl-debug = {}",
        config.platform.gtk_opengl_debug
    )
    .ok();
    writeln!(
        out,
        "gtk-single-instance = {}",
        config.platform.gtk_single_instance
    )
    .ok();
    writeln!(out, "gtk-titlebar = {}", config.platform.gtk_titlebar).ok();
    writeln!(
        out,
        "gtk-tabs-location = {}",
        config.platform.gtk_tabs_location
    )
    .ok();
    writeln!(
        out,
        "gtk-tabs-inverted = {}",
        config.platform.gtk_tabs_inverted
    )
    .ok();
    writeln!(
        out,
        "gtk-titlebar-hide-when-maximized = {}",
        config.platform.gtk_titlebar_hide_when_maximized
    )
    .ok();
    writeln!(
        out,
        "gtk-toolbar-style = {}",
        config.platform.gtk_toolbar_style
    )
    .ok();
    writeln!(
        out,
        "gtk-titlebar-style = {}",
        config.platform.gtk_titlebar_style
    )
    .ok();
    writeln!(out, "gtk-wide-tabs = {}", config.platform.gtk_wide_tabs).ok();
    writeln!(
        out,
        "gtk-horizontal-tab-scroll = {}",
        config.platform.gtk_horizontal_tab_scroll
    )
    .ok();
    for css in &config.platform.gtk_custom_css {
        writeln!(out, "gtk-custom-css = {}", path_value(css)).ok();
    }
    writeln!(out, "async-backend = {}", config.platform.async_backend).ok();

    // ---- Cursor -----------------------------------------------------------
    writeln!(out, "cursor-style = {}", cursor_style(config.cursor.style)).ok();
    if let Some(blink) = config.cursor.blink {
        writeln!(out, "cursor-style-blink = {blink}").ok();
    } else {
        writeln!(out, "cursor-style-blink =").ok();
    }
    writeln!(out, "cursor-opacity = {}", config.cursor.opacity).ok();
    writeln!(
        out,
        "cursor-click-to-move = {}",
        config.cursor.click_to_move
    )
    .ok();

    let trail = config.cursor.trail;
    write_duration(&mut out, "cursor-trail:stationary", trail.stationary);
    writeln!(
        out,
        "cursor-trail:decay = {} {}",
        trail.decay.0, trail.decay.1
    )
    .ok();
    writeln!(
        out,
        "cursor-trail:start-threshold = {} {}",
        trail.start_threshold.0, trail.start_threshold.1
    )
    .ok();
    if let Some([r, g, b]) = trail.color {
        writeln!(out, "cursor-trail:color = {r:02x}{g:02x}{b:02x}").ok();
    } else {
        writeln!(out, "cursor-trail:color = none").ok();
    }
    writeln!(
        out,
        "cursor-trail:terminal-hopping = {}",
        trail.terminal_hopping
    )
    .ok();

    // ---- Mouse ------------------------------------------------------------
    writeln!(
        out,
        "mouse-hide-while-typing = {}",
        config.mouse.hide_while_typing
    )
    .ok();
    writeln!(
        out,
        "mouse-scroll-multiplier = precision:{},discrete:{}",
        config.mouse.scroll_multiplier_precise, config.mouse.scroll_multiplier_discrete
    )
    .ok();
    writeln!(
        out,
        "scrollback:pixel-scroll = {}",
        config.mouse.pixel_scroll
    )
    .ok();

    // ---- Links and raw repeatable lists ----------------------------------
    writeln!(out, "link-url = {}", config.link_url).ok();
    writeln!(out, "link-osc8 = {}", config.link_osc8).ok();
    writeln!(out, "link-previews = {}", config.link_previews).ok();

    for remap in &config.key_remap {
        writeln!(out, "key-remap = {}", quote(remap)).ok();
    }
    for input in &config.input {
        writeln!(out, "input = {}", quote(input)).ok();
    }

    // ---- Theme ------------------------------------------------------------
    if let Some(theme) = &config.theme {
        if theme.light == theme.dark {
            writeln!(out, "theme = {}", quote(&theme.dark)).ok();
        } else {
            writeln!(
                out,
                "theme = light:{},dark:{}",
                quote(&theme.light),
                quote(&theme.dark)
            )
            .ok();
        }
    } else {
        writeln!(out, "theme =").ok();
    }

    // ---- Keybindings ------------------------------------------------------
    // Emitted after other keys, sorted for determinism. Only single-action
    // leaves fit the `trigger=action` syntax; leader sequences and chained
    // actions are intentionally omitted.
    let mut keybinds: Vec<String> = config
        .keybinds
        .set
        .bindings
        .iter()
        .filter_map(|(trigger, value)| {
            let leaf = value.as_leaf()?;
            Some(keybind_value(trigger, leaf))
        })
        .collect();
    keybinds.sort();
    for keybind in keybinds {
        writeln!(out, "keybind = {keybind}").ok();
    }

    out
}

fn keybind_value(trigger: &Trigger, leaf: &Leaf) -> String {
    format!(
        "{}={}",
        binding_trigger(&trigger.to_string(), leaf),
        leaf.action
    )
}

pub(super) fn binding_trigger(trigger: &str, leaf: &Leaf) -> String {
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

fn hex(color: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn terminal_color(color: TerminalColor) -> String {
    match color {
        TerminalColor::Rgb(rgb) => hex(rgb),
        TerminalColor::CellForeground => "cell-foreground".to_owned(),
        TerminalColor::CellBackground => "cell-background".to_owned(),
    }
}

fn quote(value: &str) -> String {
    // The config line parser strips one layer of surrounding quotes but does
    // not decode escapes, so quoting must not escape backslashes or quotes.
    // Wrap only when trimming the value would change it, or when it is empty.
    let needs_quotes = value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\\' || ch == '#');
    if !needs_quotes {
        return value.to_owned();
    }

    format!("\"{value}\"")
}

fn variation_id(id: [u8; 4]) -> String {
    String::from_utf8_lossy(&id).into_owned()
}

fn metric(modifier: MetricModifier) -> String {
    match modifier {
        MetricModifier::Absolute(value) => value.to_string(),
        MetricModifier::Percent(factor) => {
            // `Percent` stores the factor (1.2 for 20%), so reverse it and
            // round away the binary floating-point noise that would otherwise
            // print as `19.999999999999996`.
            let percent = ((factor - 1.0) * 100.0 * 1_000_000.0).round() / 1_000_000.0;
            format!("{percent}%")
        }
    }
}

fn optional_metric(out: &mut String, key: &str, value: Option<MetricModifier>) {
    match value {
        Some(modifier) => writeln!(out, "{key} = {}", metric(modifier)).ok(),
        None => writeln!(out, "{key} =").ok(),
    };
}

fn padding(top_left: u32, bottom_right: u32) -> String {
    if top_left == bottom_right {
        top_left.to_string()
    } else {
        format!("{top_left},{bottom_right}")
    }
}

/// Format a packed boolean set the way `formatter.zig` does.
fn flags(values: &[(&str, bool)]) -> String {
    let mut out = String::new();
    for (index, &(name, enabled)) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        if !enabled {
            out.push_str("no-");
        }
        out.push_str(name);
    }
    out
}

fn synthetic_style(style: FontSyntheticStyle) -> String {
    flags(&[
        ("bold", style.bold),
        ("italic", style.italic),
        ("bold-italic", style.bold_italic),
    ])
}

fn codepoint_range(range: CodepointRange) -> String {
    if range.start == range.end {
        format!("U+{:04X}", range.start)
    } else {
        format!("U+{:04X}-U+{:04X}", range.start, range.end)
    }
}

/// Encode codepoints the way `selection-word-chars` expects. The leading null
/// boundary is an implementation detail and is not written.
fn string_literal(codepoints: &[u32]) -> String {
    let mut out = String::new();
    for &codepoint in codepoints.iter().filter(|codepoint| **codepoint != 0) {
        match char::from_u32(codepoint) {
            Some('\\') => out.push_str("\\\\"),
            Some('"') => out.push_str("\\\""),
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some(ch) if ch.is_control() => {
                write!(out, "\\u{{{codepoint:x}}}").ok();
            }
            Some(ch) => out.push(ch),
            None => {
                write!(out, "\\u{{{codepoint:x}}}").ok();
            }
        }
    }
    out
}

fn path_value(value: &PathValue) -> String {
    let prefix = if value.is_optional() { "?" } else { "" };
    format!("{prefix}{}", value.path().display())
}

fn working_directory(value: &WorkingDirectory) -> String {
    match value {
        WorkingDirectory::Home => "home".to_owned(),
        WorkingDirectory::Inherit => "inherit".to_owned(),
        WorkingDirectory::Path(path) => path.clone(),
    }
}

fn command_value(value: &Command) -> String {
    match value {
        Command::Direct(args) => format!("direct:{}", args.join(" ")),
        Command::Shell(command) => format!("shell:{command}"),
    }
}

fn quick_terminal_size(value: &QuickTerminalSize) -> Option<String> {
    let primary = value.primary?;
    let mut out = primary.to_string();
    if let Some(secondary) = value.secondary {
        out.push(',');
        out.push_str(&secondary.to_string());
    }
    Some(out)
}

fn color_list(value: &ColorList) -> String {
    let colors: Vec<String> = value.colors.iter().copied().map(hex).collect();
    colors.join(",")
}

const fn padding_balance(value: PaddingBalance) -> &'static str {
    match value {
        PaddingBalance::False => "false",
        PaddingBalance::True => "true",
        PaddingBalance::Equal => "equal",
    }
}

const fn padding_color(value: PaddingColor) -> &'static str {
    match value {
        PaddingColor::Background => "background",
        PaddingColor::Extend => "extend",
        PaddingColor::ExtendAlways => "extend-always",
    }
}

const fn decoration(value: WindowDecoration) -> &'static str {
    match value {
        WindowDecoration::None => "none",
        WindowDecoration::Auto => "auto",
        WindowDecoration::Client => "client",
        WindowDecoration::Server => "server",
    }
}

const fn window_theme(value: WindowTheme) -> &'static str {
    match value {
        WindowTheme::Auto => "auto",
        WindowTheme::System => "system",
        WindowTheme::Light => "light",
        WindowTheme::Dark => "dark",
        WindowTheme::Ghostty => "ghostty",
    }
}

const fn save_state(value: WindowSaveState) -> &'static str {
    match value {
        WindowSaveState::Default => "default",
        WindowSaveState::Never => "never",
        WindowSaveState::Always => "always",
    }
}

fn background_blur(value: BackgroundBlur) -> String {
    match value {
        BackgroundBlur::Disabled => "false".to_owned(),
        BackgroundBlur::Enabled => "true".to_owned(),
        BackgroundBlur::MacosGlassRegular => "macos-glass-regular".to_owned(),
        BackgroundBlur::MacosGlassClear => "macos-glass-clear".to_owned(),
        BackgroundBlur::Radius(radius) => radius.to_string(),
    }
}

const fn cursor_style(value: CursorStyle) -> &'static str {
    match value {
        CursorStyle::Block => "block",
        CursorStyle::Bar => "bar",
        CursorStyle::Underline => "underline",
        CursorStyle::BlockHollow => "block_hollow",
    }
}
