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
rectangles inside the window. The tab bar height is reserved when
`window-show-tab-bar` says so. Callers resize each pane's PTY from those
rectangles after every layout change.

## Actions

Ghostty bindings (`new_split`, `goto_split`, `new_tab`, …) plus Mina/Partty
extensions (`toggle_float`, `new_floating_pane`, `toggle_float_follow`).
