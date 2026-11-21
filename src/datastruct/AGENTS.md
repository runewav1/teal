# Data structures

Ports of Ghostty's `src/datastruct/`.

| Module | Upstream | Status |
|---|---|---|
| `split_tree.rs` | `split_tree.zig` | core tree, spatial navigation, resize, zoom |

## Contracts

- Trees are value types: operations return a new tree instead of mutating the
  current one (`resize_in_place` is the explicit exception for live divider
  drags).
- Views are cloned on tree operations instead of being reference counted. A
  real view should therefore be a cheap handle (`PaneId`, `Arc<...>`), not a
  heavyweight terminal. This replaces upstream's `ref`/`unref` protocol.
- Ratios use `f32`; upstream stores them as `f16` to shrink history entries.
- `Handle` stays 16-bit like upstream, so a tree cannot exceed 65,535 nodes.
- The ASCII diagram formatter (`formatDiagram`) and the GObject/boxed type
  support are not ported. `format_text` is available for debugging.

## Pane integration

`SplitTree::spatial()` returns normalized `(x, y, width, height)` slots for
every node, in node-handle order. Scale those by the terminal viewport rectangle
to get pane rectangles and divider positions; no pixel sizes are stored in the
tree.
