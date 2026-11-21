# Renderer

Windows-first renderer infrastructure. The design reference is the Windows
Terminal clone at `../terminal/src/renderer`, especially:

- `atlas/README.md` — AtlasEngine/BackendD3D architecture
- `atlas/BackendD3D.cpp` — atlas allocation, instance batching, draw flow
- `atlas/shader_vs.hlsl` / `shader_ps.hlsl` — quad and shading model
- `atlas/common.h` — packed instance/atlas data types

Windows Terminal is D3D11/D2D/DirectWrite. Mina adapts the architecture to
D3D12 and its own `rustybuzz`/`swash` glyph pipeline rather than porting the
D2D code.

## Layout

| File | Responsibility |
|---|---|
| `dx12/mod.rs` | device, queue, swap chain, RTVs, command list, fence, frame loop |
| `dx12/acrylic.rs` | DirectComposition backdrop, acrylic/system-backdrop material |
| `dx12/text.rs` | root signature, PSO, atlas textures, instance buffer, batches |
| `dx12/trail.rs` | cursor trail root signature, PSO (lazy), root-constant draw |
| `cursor_trail.rs` | platform-neutral cursor trail options and animation model |
| `shaders/text_vs.hlsl` | quad expansion from `SV_VertexID` and pixel-to-NDC transform |
| `shaders/text_ps.hlsl` | R8 coverage / RGBA color atlas sampling and blending |
| `shaders/trail_vs.hlsl` / `trail_ps.hlsl` | trail quad as two triangles; cursor mask, premultiplied output |

## Current pipeline

1. `Session` feeds ConPTY bytes into `Terminal` and updates `RenderState`.
2. `Renderer` walks `RenderState` rows and cells.
3. Cell backgrounds, glyphs, decorations, and the cursor become instances.
4. Instances are grouped by layer (background/text/overlay) and atlas page.
5. New glyphs mark atlas pages dirty; whole pages are uploaded to D3D12.
6. One `DrawInstanced(6, count, 0, start)` per batch.
7. Alpha pages use mode 0, RGBA emoji pages mode 1, solid quads mode 2.

The VS generates six quad corners from `SV_VertexID`, so there is no vertex or
index buffer. The instance buffer is a persistently allocated upload heap
resource.

## Ghostty bridge decisions

- Cell backgrounds come from `RenderState` cell styles, selection, and inverse
  flags, matching Ghostty's `bg_cells` semantics. They are currently drawn as
  solid quads; Windows Terminal's cell-color bitmap is the planned optimization.
- Text is currently shaped per grapheme cell. Cross-cell run shaping and
  ligatures are a follow-up; the cell positions and styles are already correct.
- Underline/overline are drawn under glyphs and strikethrough over them,
  matching Ghostty's layer order.
- Block cursors are drawn before text and invert the cursor cell's glyph color;
  hollow/bar/underline cursors are overlays. This follows Ghostty's cursor
  ordering and Windows Terminal's cursor-part split.

## Differences from Windows Terminal

- D3D12 instead of D3D11.
- `rustybuzz` + `swash` instead of DirectWrite/D2D.
- Separate R8 alpha and RGBA8 color atlases instead of one BGRA8 atlas.
- Float instance positions/sizes for the first version instead of packed 16-bit
  fields. Packing is a later optimization.
- Whole-page atlas uploads instead of subresource dirty rectangles.
- Runtime shader compilation via `D3DCompile` (`d3dcompiler_47.dll`). Prebuilt
  DXIL should replace this once the shader set stabilizes.

## Acrylic backdrop

`BackdropOptions` (`renderer/mod.rs`) is the platform-neutral configuration.
The host builds it from the loaded `Config` with
`BackdropOptions::from_config`; `Renderer::new_with` consumes it. The Windows
backend implements it with a composition swap chain plus a DWM blur material,
following Windows Terminal's `TermControl` acrylic brush and `IslandWindow`
Mica paths.

Configuration mapping:

| Config key | Effect |
|---|---|
| `background-blur` | Enables the backdrop (Windows acrylic). `false`/`0` disables it |
| `background-opacity` | Tint/clear opacity, `0.0..=1.0`. `1.0` is opaque, so the material is only visible below `1.0` |
| `background` | Tint color, unless `MINA_ACRYLIC_TINT` overrides it |

`MINA_ACRYLIC`, `MINA_BACKGROUND_OPACITY`, and `MINA_ACRYLIC_TINT` remain as
development overrides and take precedence over the file.

- Swap chain: `CreateSwapChainForComposition` with
  `DXGI_ALPHA_MODE_PREMULTIPLIED`, hosted by a DirectComposition visual. The
  opaque path keeps `CreateSwapChainForHwnd` with `DXGI_ALPHA_MODE_IGNORE`.
- Material: `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE,
  DWMSBT_TRANSIENTWINDOW)` plus `DwmExtendFrameIntoClientArea` with `-1`
  margins (Windows 11 22H2+). DWM only paints a system backdrop under the
  frame, so without the extension the client area shows no material. Windows
  10 falls back to `SetWindowCompositionAttribute` with
  `ACCENT_ENABLE_ACRYLICBLURBEHIND`; on current Windows 11 builds that accent
  renders opaque black under a DirectComposition window, so it must stay the
  fallback.
- Inactive windows: DWM replaces a system backdrop with a solid fallback color
  while the window is unfocused. This is the platform behavior, not a bug.
- Tint: the terminal background is written into the swap chain, not the accent
  policy. The clear color is `tint * opacity` with alpha `opacity`, which is
  already premultiplied; cell backgrounds and glyphs draw on top at full alpha.
- Window style: the host must create the winit window with
  `with_no_redirection_bitmap(true)` when the backdrop is enabled
  (`src/app.rs`). Without `WS_EX_NOREDIRECTIONBITMAP`, DWM keeps a redirection
  surface under the composition visual and the material never shows. The style
  cannot be applied after window creation.
- Resize: the composition swap chain is resized in place with `ResizeBuffers`;
  the visual and material stay attached and the next `Present` + `Commit`
  shows the new size. Recreating the surface per resize leaves the window
  blank.
- Fallback: if no blur material is available, the renderer keeps the
  composition swap chain and stays translucent without blur (Windows
  Terminal's plain opacity mode). If DirectComposition itself fails, it falls
  back to the HWND path and logs that the window should be started without
  acrylic.

Environment overrides, applied by `BackdropOptions::from_config` after the file
values:

| Variable | Meaning |
|---|---|
| `MINA_ACRYLIC` | `1`/`true`/`yes`/`on` enables the backdrop, `0` disables it |
| `MINA_BACKGROUND_OPACITY` | overrides `background-opacity`, `0.0..=1.0` |
| `MINA_ACRYLIC_TINT` | overrides the tint with `RRGGBB` |

`Renderer::set_backdrop` recreates the surface when switching between opaque
and composited modes. Changing only opacity or tint applies on the next frame.
A window created without a redirection bitmap cannot switch to the opaque HWND
path at runtime, so the host decides the style once at startup.

## Cursor trail

A port of Kitty's built-in trail (`kitty/cursor_trail.c`,
`kitty/shaders/trail.slang`) via the Partty xterm.js fork's clean-room model
(`../../ParTTY/xterm.js/src/browser/renderer/shared/gpu/CursorTrailModel.ts`,
`CURSOR_TRAIL.md`). The motion equations, constants, threshold, settle test,
and corner order match it; divergences are listed in `cursor_trail.rs`.

- Model: `cursor_trail::CursorTrail` is platform-neutral. The backend feeds it
  a `TrailFrame` (surface and cell size, the drawn cursor rect from
  `TextPipeline::cursor`, cursor color, `RenderCursor::positioned_by_client`)
  and draws the returned `TrailQuad`.
- Debounce: `Terminal::cursor_positioned_by_client` counts CUP/HVP and VPA
  only, Kitty's `position_changed_by_client_at` call sites. The model stamps a
  change when it first sees it.
- Draw order: cell-background layer, trail, then glyphs and overlay cursors.
  The PSO blends premultiplied `ONE`/`INV_SRC_ALPHA`, which also matches the
  acrylic composition swap chain.
- Scheduling: `Renderer::next_frame_deadline` returns the next animation frame
  (paced by `set_frame_interval`, which the host sets from the monitor refresh
  rate) or the debounce deadline. `app.rs` merges it with scroll momentum
  wake-ups.
- Animation frames skip the cell rebuild: `Renderer::render_frame` reuses the
  instances when `Session::render_generation` is unchanged. Resize, font, and
  config changes invalidate the cache.
- Resets: surface or cell size changes (in the model) and user viewport scrolls
  (`Session::viewport_generation`, checked by the host before each frame).
- Windows' "Show animations in Windows" off disables the trail, like Partty's
  `prefers-reduced-motion`.

### Wiring into config

`CursorTrailOptions` is the platform-neutral configuration, applied with
`Renderer::set_cursor_trail` at startup and on reload. It is disabled by
default, like Kitty. Suggested keys, with the value parsers in
`cursor_trail.rs`:

| Key | Kitty option | Field | Value |
|---|---|---|---|
| `cursor-trail` | `cursor_trail` | `stationary` | milliseconds; `0` disables |
| `cursor-trail-decay` | `cursor_trail_decay` | `decay` | `FAST SLOW` seconds, `parse_decay` (default `0.1 0.4`) |
| `cursor-trail-start-threshold` | `cursor_trail_start_threshold` | `start_threshold` | `N` or `X Y` cells, `parse_start_threshold` (default `2`) |
| `cursor-trail-color` | `cursor_trail_color` | `color` | `none` or a color, `parse_color` (default `none` = cursor color) |

Until config owns these, `Renderer` starts from `CursorTrailOptions::from_env`:
`MINA_CURSOR_TRAIL`, `MINA_CURSOR_TRAIL_DECAY`,
`MINA_CURSOR_TRAIL_START_THRESHOLD`, and `MINA_CURSOR_TRAIL_COLOR`, with the
same value syntax. A config mapping should call
`CursorTrailOptions::with_env_overrides` last, as `BackdropOptions` does.

## Implemented

- Live ConPTY output through `Terminal` and `RenderState`
- Keyboard input through `winit_bridge` and `key_encode`
- Focus reporting when mode 1004 is enabled
- Cell backgrounds, selection/inverse colors
- Glyphs, CJK/emoji fallback, color emoji
- Underline/overline/strikethrough (solid single-line forms)
- Block, hollow-block, bar, and underline cursors
- Mouse input, wheel viewport scrolling with touchpad inertia, cursor shapes
- Clipboard paste and IME commit through the host input layer
- Acrylic/system backdrop with configurable opacity and tint
- Kitty-style cursor trail (options exposed; config keys not yet wired)

## Not yet implemented

- Selection gestures and search highlights
- Underline variants (double, curly, dotted, dashed)
- Cell-color bitmap upload, atlas eviction, dirty-rect uploads
- Cross-cell run shaping and ligatures
- Kitty graphics image rendering
- IME preedit rendering and candidate-window placement
- DPI/font-size changes after startup
- macOS Metal and Linux OpenGL/GTK backends

## Validation

```powershell
cargo run --bin mina
$env:MINA_DX12_DEBUG = "1"; cargo run --bin mina
```

The window should show the live ConPTY shell prompt. Type a command and resize
the window to exercise keyboard input, terminal/PTY resize, swap-chain
recreation, and the text viewport.
