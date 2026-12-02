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
terminal is drawn. Callers resize each pane's PTY from those rectangles after
each committed layout change. Animated swaps defer the fit to the final layout
rather than resizing a PTY on every tween frame.

## Actions

Ghostty bindings (`new_split`, `goto_split`, `new_tab`, …) plus Mina/Partty
extensions (`toggle_float`, `new_floating_pane`, `toggle_float_follow`).

`goto_split:next` and `goto_split:previous` cycle the visible tiled panes,
tab-local floats, and follow floats, wrapping at either end. The defaults are
Ctrl+Alt+Page Down / Page Up (Cmd+Option on macOS). Directional actions still
navigate tiled splits; zoom-hidden panes aren't focus targets.

`resize_split` resizes the focused pane in place when it floats, reusing the
same direction/amount bindings as tiled splits. Each action moves one edge and
keeps the opposite edge anchored: `right`/`down` grow, `left`/`up` shrink.
Floats stay inside the content area, with a minimum size that approximates
Partty's 220x160 pixel floor.

- **Resize:** `Ctrl+Alt+Shift+Arrow` (`Cmd+Option+Shift+Arrow` on macOS), or
  drag a tiled divider or intersection. `Alt`/`Option` + left-drag a float's
  edge or corner to resize it with the opposite edges anchored. Pane bounds
  update during the drag; PTYs refit when it ends.
- **Move:** `Alt`/`Option` + left-drag inside a float to raise and move it.
  Position-only drags reuse the current terminal grid. The compositor samples
  the lower layers at the float's current location on each frame.
- **Swap tiled panes:** `Alt+Shift+Arrow` (`Cmd+Ctrl+Option+Arrow` on macOS).
  `swap_split:<direction>` swaps with a neighbor without wrapping; the session
  and focus stay with the pane. Floats and maximized splits aren't swap targets.
- **Font zoom:** `Ctrl`/`Cmd` + `+`, `-`, or `0` (reset) changes only the
  focused pane's font and grid. `Ctrl` + vertical wheel or touchpad scroll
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

`motion.rs` shares a cubic ease-out and monotonic clock for swap and font zoom.
Set `pane-swap-duration` (default `150ms`) and `pane-zoom-duration` (default
`120ms`). `MINA_PANE_SWAP_MS` and `MINA_PANE_ZOOM_MS` override the config
(0–500 ms; `0` disables that transition). Windows reduced motion takes
precedence. Zoom previews the current grid with a uniform scale and interpolated
origin; repeated input retargets that preview. When it settles, the PTY reflows
once at the target size. Keyboard input stays live; terminal pointer input pauses
during the brief transition so it can't target a stale grid.
