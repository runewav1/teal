# Font

Font discovery, shaping, rasterization, and CPU glyph atlases.

## Stack

- `fontdb` — system font discovery and CSS-like family queries
- `rustybuzz` — HarfBuzz shaping
- `swash` — glyph scaling, alpha/color outlines, embedded bitmaps

The VT parser and terminal core remain dependency-free. Font crates are used
only at this boundary.

## Architecture

| Module | Responsibility |
|---|---|
| `mod.rs` | `FontStack`, face loading, primary/fallback selection |
| `metrics.rs` | `FaceMetrics` and integer grid `Metrics` |
| `shape.rs` | grapheme segmentation, per-cluster fallback, shaping runs |
| `raster.rs` | glyph rasterization and cache keys |
| `atlas.rs` | shelf-packed alpha/color pages and dirty regions |
| `cache.rs` | `GlyphCache` bridge used by the renderer |

## Conventions

- `FaceMetrics.descent` is negative for a normal font, matching Ghostty's +Y
  up metric convention. `swash` reports a positive descent, so the sign is
  flipped at the boundary.
- `Metrics.cell_baseline` is measured from the bottom of the cell.
- `RasterizedGlyph.left/top` are relative to the baseline/pen origin. In
  particular, `top` is the positive-up distance from the baseline to the top
  of the bitmap; a renderer draws at `baseline_y - top`.
- Fallback is per grapheme cluster. Emoji clusters try color faces first;
  otherwise the primary face wins before the emoji and remaining curated
  fallbacks. A full system database scan is the last resort. Only the primary
  and its available bold face load at startup. Coverage probes retain bytes
  only for selected faces; faces from the same collection share one snapshot.
- The primary family's bold weight is loaded when available (Cascadia Mono
  Bold, Consolas Bold, …). SGR bold uses that face without synthetic
  embolden. Synthetic embolden is the fallback only, at Ghostty's FreeType
  strength (`size_px / 32`). Italic / bold-italic face selection is still a
  follow-up. `bold-color` stays unset by default (Ghostty / Alacritty);
  Windows Terminal's default is bright-only (`bold-color = bright`).
- Atlas pages are 1024x1024 with one pixel of padding. Alpha pages are R8;
  color pages are RGBA8. Dirty regions are coarse rectangles for upload.

## Testing

Committed tests must mirror upstream Ghostty tests; font-crate integrations
are validated with temporary external harnesses. A useful check renders
`Hello, World! 你好 😀 é` at 32 px and verifies shaping, CJK fallback, color
emoji, rasterization, and atlas placement.

## Next

Atlas upload and instanced glyph quads now exist in `renderer/win/text.rs`.
The next renderer step is to replace the static sample line with live
`RenderState` rows: cell backgrounds, glyph runs, cursor, underline,
strikethrough, and selection.
