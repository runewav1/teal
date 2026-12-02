# Config

Port of Ghostty's `src/config/`. The terminal core stays dependency-free; this
module uses only `std`.

## Status

This is a 1:1 port of the configuration surface in `Config.zig` (214 fields).
Every field is represented except Ghostty's internal `_xdg-terminal-exec`
(which its parser skips) and the C/API plumbing.

Modules:

- `value.rs` — bool/int/float parsing, comma splitting, quoting, `Duration`,
  `Limit`, and the `config_enum!` / `flags_struct!` macros
- `file.rs` — `key = value` syntax, BOM handling, default paths, theme search
- `path.rs` — `Path`/`RepeatablePath` semantics and `~/` expansion
- `color.rs` — `Color`, `TerminalColor`, `BoldColor`, `Palette`, `Theme`
- `font.rs` — families, styles, features, variations, synthetic styles,
  shaping breaks, alpha blending, grapheme width, FreeType flags, metric
  modifiers
- `codepoint_map.rs` — `font-codepoint-map` and `clipboard-codepoint-map`
- `window.rs` — padding, balance, padding color, decorations, window theme,
  save state, tabs, subtitle, colorspace, position, fullscreen, drag handle,
  resize overlays, background blur, opacity clamping
- `keybind.rs` — `keybind = trigger=action` plus the cross-platform defaults
- `terminal.rs` — scrollback limits, scrollbar, scroll-to-bottom, clipboard,
  selection, search colors, OSC reporting, image limit, VT feature gates
- `background.rs` — background image, opacity cells, split appearance
- `quick_terminal.rs` — quick terminal position/size/layer/behavior
- `app.rs` — commands, working directory, env, notifications, bell,
  shell integration, custom shaders, auto-update, close/quit behavior
- `platform.rs` — macOS, GTK, Linux cgroup, async backend
- `link.rs` — `link-previews`
- `conditional.rs` — typed conditional state (`theme`, `os`)
- `mod.rs` — loading order, includes, theme overlay, diagnostics, clamping,
  conditional rebuilds

## Supported keys

### Includes, theme, colors

`config-file`, `config-default-files`, `theme`, `background`, `foreground`,
`cursor-color`, `cursor-text`, `selection-background`, `selection-foreground`,
`bold-color`, `palette`, `palette-generate`, `palette-harmonious`,
`search-foreground`, `search-background`, `search-selected-foreground`,
`search-selected-background`, `minimum-contrast`, `faint-opacity`

### Font

`font-family`, `font-family-bold`, `font-family-italic`,
`font-family-bold-italic`, `font-style`, `font-style-bold`,
`font-style-italic`, `font-style-bold-italic`, `font-synthetic-style`,
`font-feature`, `font-size`, `font-variation`, `font-variation-bold`,
`font-variation-italic`, `font-variation-bold-italic`, `font-codepoint-map`,
`clipboard-codepoint-map`, `font-thicken`, `font-thicken-strength`,
`font-shaping-break`, `alpha-blending`, `adjust-cell-width`,
`adjust-cell-height`, `adjust-font-baseline`, `adjust-underline-position`,
`adjust-underline-thickness`, `adjust-strikethrough-position`,
`adjust-strikethrough-thickness`, `adjust-overline-position`,
`adjust-overline-thickness`, `adjust-cursor-thickness`,
`adjust-cursor-height`, `adjust-box-thickness`, `adjust-icon-height`,
`grapheme-width-method`, `freetype-load-flags`

### Window and terminals

`title`, `window-width`, `window-height`, `window-padding-x`,
`window-padding-y`, `window-padding-balance`, `window-padding-color`,
`window-decoration`, `window-theme`, `window-save-state`,
`window-inherit-font-size`, `window-inherit-working-directory`,
`tab-inherit-working-directory`, `split-inherit-working-directory`,
`window-vsync`, `window-title-font-family`, `window-subtitle`,
`window-colorspace`, `window-position-x`, `window-position-y`,
`window-step-resize`, `window-new-tab-position`, `window-show-tab-bar`,
`window-titlebar-background`, `window-titlebar-foreground`, `drag-handle`,
`resize-overlay`, `resize-overlay-position`, `resize-overlay-duration`,
`focus-follows-mouse`, `maximize`, `fullscreen`, `background-opacity`,
`background-opacity-cells`, `background-blur`, `background-blur-unfocused`,
`unfocused-split-opacity`,
`unfocused-split-fill`, `split-divider-color`, `split-preserve-zoom`,
`background-image`, `background-image-opacity`, `background-image-position`,
`background-image-fit`, `background-image-repeat`

### Cursor, mouse, clipboard, selection, scrollback

`cursor-style`, `cursor-opacity`, `cursor-style-blink`, `cursor-click-to-move`,
`mouse-hide-while-typing`, `mouse-scroll-multiplier`, `mouse-shift-capture`,
`mouse-reporting`, `click-repeat-interval`, `scroll-to-bottom`,
`scrollback-limit-bytes`, `scrollback-limit-lines`, `scrollback-compression`,
`scrollbar`, `clipboard-read`, `clipboard-write`,
`clipboard-write-limit-bytes`, `clipboard-trim-trailing-spaces`,
`clipboard-paste-protection`, `clipboard-paste-bracketed-safe`,
`copy-on-select`, `right-click-action`, `middle-click-action`,
`selection-clear-on-typing`, `selection-clear-on-copy`, `selection-word-chars`,
`title-report`, `image-storage-limit`, `osc-color-report-format`,
`desktop-notifications`, `progress-style`, `wait-after-command`,
`abnormal-command-exit-runtime`, `term`, `enquiry-response`,
`vt-kam-allowed`, `vt-window-resize-allowed`, `vt-xt-checksum-report`,
`vt-xt-checksum-extension`

### Process, app, and integration

`language`, `class`, `x11-instance-name`, `working-directory`, `command`,
`initial-command`, `env`, `input`, `notify-on-command-finish`,
`notify-on-command-finish-action`, `notify-on-command-finish-after`,
`bell-features`, `bell-audio-path`, `bell-audio-volume`, `app-notifications`,
`custom-shader`, `custom-shader-animation`, `auto-update`,
`auto-update-channel`, `shell-integration`, `shell-integration-features`,
`command-palette-entry`, `key-remap`, `keybind`

### Quick terminal

`quick-terminal-position`, `quick-terminal-size`, `quick-terminal-screen`,
`quick-terminal-animation-duration`, `quick-terminal-autohide`,
`quick-terminal-space-behavior`, `quick-terminal-keyboard-interactivity`,
`gtk-quick-terminal-layer`, `gtk-quick-terminal-namespace`

### Platform

`macos-non-native-fullscreen`, `macos-window-buttons`, `macos-titlebar-style`,
`macos-titlebar-proxy-icon`, `macos-dock-drop-behavior`, `macos-option-as-alt`,
`macos-window-shadow`, `macos-hidden`, `macos-auto-secure-input`,
`macos-secure-input-indication`, `macos-applescript`, `macos-icon`,
`macos-custom-icon`, `macos-icon-frame`, `macos-icon-ghost-color`,
`macos-icon-screen-color`, `macos-shortcuts`, `linux-cgroup`,
`linux-cgroup-memory-limit`, `linux-cgroup-processes-limit`,
`linux-cgroup-hard-fail`, `gtk-opengl-debug`, `gtk-single-instance`,
`gtk-titlebar`, `gtk-tabs-location`, `gtk-tabs-inverted`,
`gtk-titlebar-hide-when-maximized`, `gtk-toolbar-style`, `gtk-titlebar-style`,
`gtk-wide-tabs`, `gtk-horizontal-tab-scroll`, `gtk-custom-css`,
`async-backend`

### Links

`link`, `link-url`, `link-osc8`, `link-previews`

Mina also supports `pane-animation-speed` (`off`, `fast`, `smooth`, `slow`),
`pane-swap-duration`, `pane-zoom-duration`,
`scroll-to-zoom`, `scroll-zoom-step`, `cursor-trail`, `cursor-trail-decay`,
`cursor-trail-start-threshold`, `cursor-trail-color`,
`cursor-trail-terminal-hopping`, and `background-blur-unfocused`. These settings are printed by `+show-config` and
take effect on config reload.

Anything else produces an `unknown field` diagnostic.

## Compatibility handlers

Ported from `Config.compatibility` and applied only when normal parsing fails,
matching `cli.args.parse`:

| Deprecated key/value | Effect |
| --- | --- |
| `background-blur-radius` | renamed to `background-blur` |
| `adw-toolbar-style` | renamed to `gtk-toolbar-style` |
| `gtk-tabs-location = hidden` | `window-show-tab-bar = never` |
| `cursor-invert-fg-bg` | `cursor-color = cell-foreground`, `cursor-text = cell-background` |
| `selection-invert-fg-bg` | selection colors use cell colors |
| `bold-is-bright` | `bold-color = bright` |
| `gtk-single-instance = desktop` | `detect` |
| `macos-dock-drop-behavior = window` | `new-window` |
| `scrollback-limit` | renamed to `scrollback-limit-bytes` |
| `copy-on-select = true/false` | `primary`/`clipboard`/`none` depending on platform |

## Loading

`Config::load()` mirrors Ghostty's order:

1. defaults
2. `MINA_CONFIG`, or `$XDG_CONFIG_HOME/mina/config` / `~/.config/mina/config`
3. recursive `config-file` includes, each unique file at most once
4. theme, loaded as a base with the user's entries replayed on top
5. `finalize` clamping

Every effective entry is recorded so the theme replay applies the same values,
including entries from included files. Replayed errors are not diagnosed again.
Entries loaded from a theme are tagged with the appearance that selected the
theme.

Themes are selected from `MINA_THEME=light|dark` via `conditional::State`
(default dark). A theme name is looked up in, in order:

1. `<config dir>/themes/<name>`
2. `MINA_RESOURCES_DIR/themes/<name>`, or `<prefix>/share/mina/themes/<name>`

An absolute path or `~/` path is loaded directly; other names may not contain a
path separator, matching upstream. Theme files may set any supported key except
`theme` and `config-file`, which are ignored like upstream.

Install the pinned Ghostty theme collection with
`pwsh -File scripts/install-ghostty-themes.ps1`. The script uses
`MINA_RESOURCES_DIR` if set, otherwise `target/share/mina` for Cargo builds.
For a packaged executable, pass `-ResourcesDir` with the install's `share/mina`
path. Existing files are kept. Use `mina +list-themes` to see the names you can
set with `theme = Name`. The three upstream names containing `:` use `：`
instead so they work in Windows filenames and Mina config.
[Theme licenses and sources are tracked upstream](https://github.com/mbadolato/iTerm2-Color-Schemes/blob/c7fd7a8/licenses.yml).

`change_conditional_state` rebuilds the configuration for a new appearance,
re-reading the variant's theme file, and returns `None` when the state cannot
affect this configuration (for example, a single theme was configured).

An empty value resets repeatable lists, optional values, and most scalar
fields to their declared default.

## Empty values

Ghostty's `cli.args.parseIntoField` intercepts an empty value (`key =`) before
dispatching to the field's parser: any field with a declared default is reset to
that default. Mina mirrors this for all 213 keys:

- optional fields (`?Color`, `?Path`, `?bool`, `?u32`/`?i16`/`?u64`,
  `?[]const u8`, `?WorkingDirectory`, `?Command`, `?Theme`, ...) become unset
  (`None`);
- repeatable strings, paths, maps, and codepoint maps clear their list;
- non-optional scalars, enums, flags, `Duration`, `Limit`, `ColorList`, and
  colors reset to their declared default (for example `font-size =` restores
  the platform default, `background-blur =` becomes `false`);
- `link =` clears the (unimplemented) link list, while a non-empty `link` still
  reports `not implemented`.

A bare key (`key`, no `=`): booleans become `true` — including optional
booleans, which become `Some(true)` — and every other type reports
`value required`, matching upstream.

This makes the `Mode::All` output of `+show-config --default`, which prints
`key =` for unset optionals, round-trip through the parser with no diagnostics.

## Contracts

- `Config::load_file` does not load includes or finalize. Call
  `load_pending_includes()` and `finalize()` explicitly.
- `Config::reload()` re-reads files and themes and replays the saved
  `--key[=value]` CLI overrides, so runtime reload does not lose them.
- The app watches the main config, its includes, and the active theme.
  An editor's write or atomic replacement triggers validation after a short
  quiet period. A rejected save leaves the running settings in place and
  reports diagnostics to stderr. `reload_config` uses the same apply path.
  Existing panes get live colors, font and padding, and input settings.
  Window decorations and switching acrylic on or off require a restart.
- `apply_cli_arg("--theme=x")` marks the theme as unloaded; call `finalize()` to
  apply the overlay.
- Diagnostics are recoverable and ordered by load time. `Display` produces
  `path:line:key: message`, matching Ghostty's diagnostic shape.
- Paths become absolute relative to the file that declared them. Relative
  includes are resolved against that file, not the process working directory.
- Values are owned; there is no arena. `Config` is `Clone` but not `Copy`.
- Keybind insertion order is not observable because `binding::Set` uses a
  `HashMap`.
- `format_config` still formats the original fields only. Newly added fields
  are parsed and stored but not emitted by `+show-config` until the formatter
  (owned separately) covers them.

## Remaining gaps

- `link` reports `not implemented` exactly like upstream's current
  `RepeatableLink.parseCLI`.
- `key-remap`, `command-palette-entry`, and `input` are stored verbatim; the
  input layer does not consume them yet.
- `conditional::State.os` is recorded but no user-facing conditional syntax
  exists in this Ghostty revision, and no option is gated on it.
- Theme files are installed separately. `MINA_THEME` is the only appearance source.
- `click-repeat-interval` stays at its configured value (default `0`); Ghostty
  replaces `0` with the OS double-click interval (falling back to 500 ms)
  during `finalize`. Mina leaves that to the runtime so configuration loading
  stays deterministic.
- `duration` errors distinguish only "value required" and "invalid value";
  upstream has additional internal error names but reports the same messages.
- `osc52`, `search-url`, and `font-builtin-synthesis` do not exist in this
  Ghostty revision. OSC 52 is governed by `clipboard-read`/`clipboard-write`;
  search URL handling moved to `link`/`link-url`; synthetic styles use
  `font-synthetic-style`.
- Runtime behavior (renderer, app, terminal wiring) belongs to other modules.

## Runtime wiring

Parsing covers every field; this tracks which ones the app actually honors.

Wired:

- Launch (`session.rs`): `command`, `initial-command`, `working-directory`,
  `env`, `term` (Ghostty's default `xterm-ghostty` becomes `xterm-256color`
  because Mina ships no terminfo entry). `shell:` commands are split with
  Windows quoting rules instead of `/bin/sh -c` on Windows.
- Working-directory inherit (`action.rs` / `session.rs`): OSC 7 / OSC 9;9 /
  iTerm CurrentDir decode via `terminal::pwd`; `Session::cwd()` feeds
  `split-inherit-working-directory`, `tab-inherit-working-directory`, and
  (when multi-window lands) `window-inherit-working-directory`. Override
  wins over config `working-directory` for that spawn only.
- Shell integration (`shell_integration/`): Windows default shell is
  **pwsh** (then Windows PowerShell), not cmd. `shell-integration` /
  `shell-integration-features` set `GHOSTTY_SHELL_FEATURES` /
  `MINA_SHELL_FEATURES`. Detect/inject wraps **pwsh** (OSC 7 via `mina.ps1`)
  and **bash** (Ghostty `ENV` + `--posix`). Fish / zsh / elvish / nushell
  get features env only until their script trees are vendored.
- Terminal effects (`effects.rs`): `title-report`, `enquiry-response`,
  `clipboard-read`, `clipboard-write` (`ask` denies until a prompt exists),
  `clipboard-write-limit-bytes`, `vt-xt-checksum-report`,
  `vt-xt-checksum-extension`, `vt-window-resize-allowed`,
  `image-storage-limit`; OSC 0/2 titles reach the window unless `title` is
  set.
- Exit (`app.rs`): `wait-after-command`, `abnormal-command-exit-runtime`.
- Bell: `bell-features` `system`, `attention`, `title` (`audio`, `border` not
  yet).
- Input: `mouse-scroll-multiplier`, `scroll-to-bottom`, `mouse-reporting`,
  `mouse-shift-capture`, `mouse-hide-while-typing`,
  `focus-follows-mouse`, `scroll-to-zoom`, `scroll-zoom-step`,
  `clipboard-paste-protection` (refuses instead of prompting),
  `clipboard-paste-bracketed-safe`, `clipboard-trim-trailing-spaces`,
  `selection-clear-on-copy`, `selection-clear-on-typing`, `click-repeat-interval`,
  `selection-word-chars`, `copy-on-select`, `keybind`. Set
  `copy-on-select = clipboard` to copy when a selection is completed, or
  `none` to disable it (the Windows default). `primary` targets X11's primary
  selection, and `both` also writes the system clipboard.
- Window: `title`, `window-width`/`window-height` (cells), `window-position-x`
  /`-y`, `maximize`, `fullscreen` (borderless on Windows),
  `window-decoration` (`auto`/`client` are borderless with an invisible top
  drag band on Windows, `server` keeps the native frame, `none` is borderless),
  `window-theme`, `window-padding-x`/`-y`. `window-show-tab-bar` is parsed and
  stored but no bar is drawn; the terminal fills the window.
- Window actions: `window_maximize`, `window_restore`,
  `window_move_next_monitor`, and `window_move_prev_monitor`; on Windows their
  defaults are Partty's Alt+Shift+Up/Down/Right/Left, and Alt+Shift+primary drag
  moves the window from anywhere in the client area.
- Colors and cursor: `background`, `foreground`, `cursor-color` (including
  `cell-foreground`/`cell-background`), `cursor-text`, `cursor-opacity`,
  `selection-background`, `selection-foreground`, `bold-color`,
  `faint-opacity`, `palette`, `cursor-style`, `cursor-style-blink`; backdrop
  `background-opacity`, `background-opacity-cells`,
   `background-blur`, `background-blur-unfocused`,
   `unfocused-split-opacity`, `unfocused-split-fill`;
   `font-family` (first entry), `font-size`;
  `scrollback-limit-bytes`/`-lines`.

Not wired yet, roughly in priority order:

1. Renderer colors: `minimum-contrast`,
   `window-padding-balance`, `window-padding-color`,
   `palette-generate`/`-harmonious`.
2. Fonts: styled families, `font-style*`, `font-feature`, `font-variation*`,
   `font-codepoint-map`, `font-synthetic-style`, `font-thicken*`, `adjust-*`.
3. Mouse gestures: `right-click-action`, `middle-click-action`,
   `cursor-click-to-move`.
4. Links: `link-url`, `link-osc8`, `link-previews`.
5. Notifications: `desktop-notifications`, `notify-on-command-finish*`,
   `progress-style`. Shell-integration inject covers pwsh/bash; remaining
   shells and sudo/ssh feature consumers still open.
6. Rendering extras: `background-image*`, `custom-shader*`, `scrollbar`,
   `window-vsync`, `resize-overlay*`, `window-step-resize`,
   `osc-color-report-format`, `vt-kam-allowed`, search colors.
7. Multi-window extras still open: `confirm-close-surface`,
   `quit-after-last-window-closed*`, `key-remap`, `command-palette-entry`.
   Tabs, tiled splits, and floating/follow panes are wired through
    `workspace` (`window-show-tab-bar`, `split-divider-color`). Inherit-cwd
   flags are wired; shell-integration injection is not.
8. Not applicable on Windows: `macos-*`, `gtk-*`, `linux-cgroup*`,
   `quick-terminal-*` (no quick terminal yet), `x11-instance-name`, `class`.

## Next

1. Vendor fish/zsh/elvish/nushell integration trees; polish split divider
   color.
2. Teach the formatter about any new fields.
3. Add system appearance detection behind `conditional::State`.
4. Add a `validate-config` CLI.
