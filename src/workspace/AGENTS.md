# Workspace

Window-level tabs, tiled splits, and floating panes.

## Model

- Each **pane** owns a [`Session`](../session.rs) and a stable [`PaneId`].
- Each **tab** owns a Ghostty [`SplitTree`](../datastruct/split_tree.rs) of
  pane ids, plus a map of tab-local floating geometry.
- **Follow floats** live on the workspace so they stay visible across tab
  switches (Partty's `follow` / `followMount` behavior).
- Floating leaves stay in the split tree and are pruned when computing the
  tiled spatial layout, matching Partty's `pruneFloatingLeaves`.

## Layout

[`layout.rs`](layout.rs) turns the active tab + follow floats into pixel
rectangles inside the window. The window **is** the terminal workspace: the
application passes `show_bar = false`, so the content rect is the full window
and no tab bar or chrome strip is reserved. Tabs are switched with actions.
The tab-bar layout code remains for a future overlay, but nothing above the
terminal is drawn. Terminal grids fit the bounds being drawn, including during
layout transitions and resize drags. Only changed grids are reflowed; the IO
thread coalesces resize notifications to the PTY.

## Actions

Ghostty bindings (`new_split`, `goto_split`, `new_tab`, …) plus Mina/Partty
extensions (`toggle_float`, `new_floating_pane`, `toggle_float_follow`).

`Ctrl+1` through `Ctrl+9` select tabs by position; `Ctrl+0` selects the tenth.
A shortcut for a tab that does not exist does nothing. `Ctrl+Tab` invokes
`last_accessed_tab` to toggle between the current tab and the most recently
used open tab. Tab reordering preserves this history. Use standard `keybind`
entries to change these defaults.

`goto_split:next` and `goto_split:previous` cycle the visible tiled panes,
tab-local floats, and follow floats, wrapping at either end. The defaults are
Ctrl+Alt+Page Down / Page Up (Cmd+Option on macOS). The directional bindings
also navigate floats. When floats are present, focus prefers nearby panes in
the same horizontal or vertical lane, then falls back to diagonal or wrapped
neighbors. Zoom-hidden panes aren't focus targets.

`resize_split` resizes the focused pane in place when it floats, reusing the
same direction/amount bindings as tiled splits. Each action moves one edge and
keeps the opposite edge anchored: `right`/`down` grow, `left`/`up` shrink.
Floats stay inside the content area, with a minimum size that approximates
Partty's 220x160 pixel floor.

- **Resize:** `Ctrl+Alt+Shift+Arrow` (`Cmd+Option+Shift+Arrow` on macOS), or
  drag a tiled divider or intersection. `Alt`/`Option` + left-drag a float's
  edge or corner to resize it with the opposite edges anchored. Pane bounds
  and terminal grids update together at frame cadence.
- **Move:** `Alt`/`Option` + left-drag inside a float to raise and move it.
  Position-only drags reuse the current terminal grid. The compositor samples
  the lower layers at the float's current location on each frame.
- **Swap tiled panes (Windows):** `Ctrl+Shift+Arrow`.
  `swap_split:<direction>` swaps with a neighbor without wrapping; the
  session and focus stay with the pane. Floats and maximized splits aren't
  swap targets. Rebind or remove defaults with standard `keybind` entries,
  for example `keybind = ctrl+shift+left=unbind` and
  `keybind = performable:alt+j=swap_split:left`.
- **Font zoom:** `Ctrl`/`Cmd` + `+` or `-` changes only the focused pane's
  font and grid. `reset_font_size` is rebindable (default `Cmd+0` on macOS).
  `Ctrl` + vertical wheel or touchpad scroll
  also zooms the focused pane, even in application mouse mode. This is
  separate from `toggle_split_zoom`.

Interactive sizes are limited to 6–32 in Mina's font-size units, with a
pane-fit check to avoid growing a cell beyond its padded area. Reset restores
the configured size if it fits. Debug builds can set `MINA_WIDE_ZOOM=1` to
test sizes from 2–128 without bypassing the pane-fit check or DX12's physical
font size limits.

`focus-follows-mouse = true` focuses the visible pane under a moving pointer
inside the active window. It does not change focus during drags or animations.
`scroll-to-zoom` toggles Ctrl+wheel zoom; `scroll-zoom-step` sets the change per
notch (default `1.0`).

`motion.rs` uses `renderer/animation.rs` for tiled layout and font zoom timing.
New splits grow inward from the edge of the split pane. Closing a tile
(including when its child exits) lets surviving tiles reclaim its space.
`pane-animation-speed` scales `pane-swap-duration` (default `150ms`) and
`pane-zoom-duration` (default `120ms`). The swap duration also controls split
creation and close. `fast` uses two-thirds of the duration,
`smooth` (default) leaves it unchanged, `slow` uses 1.5×, and `off` disables
both transitions. `MINA_PANE_SWAP_MS` and `MINA_PANE_ZOOM_MS` set exact durations
in milliseconds unless the preset is `off`. Durations cap at `500ms`;
`0` disables the corresponding transition. Windows reduced motion takes
precedence. Zoom previews the current grid with a uniform scale and interpolated
origin; repeated input retargets that preview. When it settles, the PTY reflows
once at the target size. Keyboard input stays live; terminal pointer input pauses
during the brief transition so it can't target a stale grid.
