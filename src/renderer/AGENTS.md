# Renderer

`mod.rs` selects the backend at compile time and exposes it through
`renderer::Renderer`. Windows compiles `win/`, which owns DX12, DXGI,
DirectComposition, and HLSL. Linux and macOS currently compile the
`unsupported.rs` placeholder. Keep graphics API types and platform policy in
the selected backend; shared code should produce geometry or rendering inputs.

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
| `win/mod.rs` | DX12 device, queue, swap chain, RTVs, command list, fence, frame loop |
| `win/acrylic.rs` | DirectComposition backdrop, acrylic/system-backdrop material and overrides |
| `win/composite.rs` | DX12 backdrop snapshots, blur, and isolated layer composition |
| `win/text.rs` | root signature, PSO, atlas textures, instance buffer, batches |
| `win/trail.rs` | cursor trail root signature, PSO (lazy), root-constant draw |
| `win/shell.rs` | application-shell rounded-panel root signature, PSO (lazy), root-constant draw |
| `shell.rs` | platform-neutral shell panels, text, and command-island geometry |
| `effects.rs` | in-window backdrop effect parameters |
| `animation.rs` | platform-neutral transition timing, frame deadlines, and interpolation |
| `cursor_trail.rs` | platform-neutral cursor trail options and animation model |
| `cell_glyph.rs` | backend-independent coverage rectangles for built-in block and box glyphs |
| `padding.rs` | backend-independent policy for extending cell backgrounds into padding |
| `win/shaders/` | Windows HLSL for text, shell panels, and cursor trails |

## Current pipeline

1. `Session` feeds ConPTY bytes into `Terminal` and updates `RenderState`.
2. The host coalesces PTY `Wakeup`s to the monitor refresh interval and skips
   empty drains; Present signals a fence without blocking so the event loop can
   drain more output while the GPU finishes.
3. `Renderer` walks dirty `RenderState` rows (partial) or the full viewport
   (full / cold cache).
4. Cell backgrounds fill a cols×rows color bitmap (shader mode 4); glyphs,
   decorations, and the cursor become instances.
   The shared bitmap texture and SRV are sized once for the largest visible
   grid on each axis. Every back buffer and pane owns its own staging buffer
   and one-instance quad buffer, so a frame can write them while earlier frames
   are still on the GPU; the bitmap texture itself is rewritten in command
   order, immediately before each pane's draw. Sharing one staging buffer
   across panes in a frame makes every pane's copy read the last pane's
   bitmap, which leaks another pane's animation into a blank pane.
   Single-codepoint ASCII cells take a zero-allocation path:
   `GlyphCache` caches the resolved face/glyph and a `SimpleGlyph` (atlas
   kind/page, UVs, pixel size, and left/top offsets) in fixed arrays, and plain
   `Style::DEFAULT` cells skip fg/bg resolution, selection, and decoration work.
   Each row reserves its instance vector for one instance per column, and the
   background row is memset once so only explicit fills are written.
   Block glyphs on translucent backgrounds are emitted as
   `BatchKind::OpaqueSolid`: a premultiplied fill drawn with the no-blend
   background pipeline, so the glyph replaces the cell fill at the same alpha
   instead of stacking a second translucent layer.
5. Instances are grouped by layer (background/text/overlay) and atlas page.
6. New glyphs mark atlas pages dirty; whole pages are uploaded to D3D12.
7. One `DrawInstanced(6, count, 0, start)` per batch.
8. Alpha pages use mode 0, RGBA emoji pages mode 1, solid quads mode 2, pane
   overlays mode 3, cell-color bitmap mode 4.
9. After Present the host calls `RenderState::clean()` so the next update only
   marks rows that change.

The VS generates six quad corners from `SV_VertexID`, so there is no vertex or
index buffer. The instance buffer is a persistent upload-heap resource split
into one slot per swap-chain buffer. Each slot is rewritten only after the
fence for the frame that last used it, so up to three frames can overlap.
Cached geometry that skips the cell walk still has to be copied into the
current frame's slot; the slot belongs to the back buffer, not the content.

## Presentation transitions

`animation.rs` provides a monotonic cubic ease-out timeline and fixed-size
value tracks. Multiple tracks can share one progress sample, and the host
wakes at the next monitor interval or when the transition ends. Workspace
swap and font zoom use these tracks for pane bounds and grid presentation.
The workspace remains authoritative for layout. The host retargets from
sampled visuals and honors reduced motion. Layout transitions fit terminal
grids to the sampled bounds on each frame; font zoom refits on settle.

## Application shell layer

`ShellFrame` borrows an ordered list of rounded panels and single-line text.
Both accept screen-space clips and z-indices. Equal z-indices keep submission
order. Panels have independent fill and border alpha. Labels take a baseline
anchor, horizontal alignment, DPI-scaled size, color, and weight. Labels use
the existing font fallback, glyph atlas, and frame instance upload; temporary
UI batches never become part of the terminal geometry cache.

`BackdropBlur` specifies a physical-pixel radius and an independent strength.
The DX12 compositor copies only the visible region plus its kernel margin,
filters premultiplied pixels from already-drawn layers, and writes back through
the same rounded mask and clip as the panel. Floating panes use the same effect
with an isolated foreground; their text opacity is preserved. The backdrop
scratch texture is lazy, the second texture exists only for isolated draws,
and descriptor changes and releases are fenced. This is separate from desktop
acrylic.

`island_layout` provides the shared command-island geometry below the chrome.
The application currently submits an empty shell frame. View state, input
routing, and control layout belong to the application.

## Borderless window

On Windows, `window-decoration = auto` is client-side: the native caption is
removed and the terminal fills the entire window. `server` keeps the native
frame; `none` is borderless without a drag band. There is no titlebar, tab bar,
or visible chrome. The host implements the missing pieces itself:

- an invisible 6 px band just below the 4 px top resize border calls
  `Window::drag_window()`; nothing is drawn there;
- Alt+Shift + primary drag anywhere in the client area also calls
  `Window::drag_window()`, before the terminal can start a selection, matching
  Partty;
- double-click in that band toggles maximize;
- right-click in that band calls `Window::show_window_menu` for the system
  menu;
- a 4 px border/corner drag resizes the window, because winit removes
  `WS_SIZEBOX` from undecorated windows;
- `window_move_next_monitor` / `window_move_prev_monitor` move the window
  across the monitor list, preserving its relative offset and re-maximizing on
  the destination; `window_maximize` / `window_restore` set the maximized
  state. On Windows the defaults are Partty's Alt+Shift+Right/Left/Up/Down;
- `window-decoration = client` requests the same behavior on other platforms.

`mina` is a console-subsystem binary so CLI modes keep stdout/stderr. After
the window is created, `app.rs` hides the console only when this process owns it
(`GetConsoleProcessList` returns one); launching from an existing terminal
leaves that terminal visible.

## Multi-pane geometry cache

`Renderer::render_panes` keeps one instance buffer per frame and one batch list,
but builds cell geometry through `TextPipeline::build_frame`, which caches each
pane's instances and batches. This is the practical form of Windows Terminal's
"only rebuild changed surfaces" behavior.

- Key: `PaneKey { id, focused, font_px }`. Content is tracked separately via
  `CachedPane::generation` (`Session::render_generation`) and
  `RenderState::dirty` / per-row `dirty`.
- Cache: `TextPipeline::panes` holds per-row geometry, a cell-color bitmap,
  and assembled instances/batches. Batch starts are pane-local so a cached pane
  can be appended at any instance offset.
- Frame reuse: when ordered keys and generations match the previous frame, the
  assembly is skipped, but the cached instances are still copied into the
  current back buffer's instance slot. Reusing the cached CPU vectors without
  that upload would draw a stale snapshot left by an earlier frame.
- Partial rebuild: `Dirty::Partial` rebuilds only rows with `row.dirty`;
  `Dirty::Full` or a cold cache rebuilds the pane. Unchanged panes are copied
  from their cache. The whole instance buffer slot is uploaded once per frame;
  at a 200×60 grid that copy is ~0.05 ms, so the cell walk, not the upload, is
  the current per-frame cost.
- Invalidation: `TextPipeline::invalidate_geometry` clears the cache on font
  size, configuration (font, padding, colors) and surface resize changes. These
  affect every pane and the atlas, so per-pane keys are not enough.
- Eviction: after assembling a frame, cached panes that are not visible in it
  are dropped, so tab switches and closed panes do not grow the cache.
- Atlas pages are never rewritten after creation (no eviction yet), so cached
  instance UVs stay valid while a pane's key is unchanged.

`MINA_RENDER_DEBUG=1` prints a summary every two seconds while frames are being
drawn: frames, frames that rebuilt a pane, panes rebuilt, instances/KiB
uploaded, and average milliseconds for the GPU wait, build (with cell walk,
assembly, and upload), background bitmap, draw recording, submit, total frame,
and host drain. It prints nothing while idle because no frames are drawn.
`MINA_RENDER_CACHE=0` disables the cache so an uncached frame can be measured
against a cached one on the same binary.

## Renderer performance

Measured on the development machine (Intel Iris Xe, 48 Hz panel) with a
200×60 grid, 600 full repaints at a 10 ms cadence, release build:

| Phase | Before | After |
|---|---:|---:|
| Cell walk | 5.16 ms | 0.60–0.80 ms |
| Build (walk + assemble + upload) | 5.26 ms | 0.72–0.90 ms |
| Draw recording | 0.46 ms | 0.08–0.14 ms |
| Renderer frame total | 6.23 ms | 1.40–1.70 ms |

`submit` includes `Present(1)` and can block for a full vsync, so the wall-time
total is not a CPU number; use the phase timings for renderer work.

The same 600-repaint workload used 0.70–0.97 s of total process CPU for Mina
versus 0.55–2.75 s for Alacritty 0.17 across five runs (median 0.77 s vs
1.27 s). Most of the gain came from removing two `Vec` allocations per shaped
cell and the per-cell charmap/atlas hashes, reserving row instance storage, and
reusing the background upload buffers instead of creating GPU resources every
frame. Re-measure with a temporary harness outside the repository; the debug
phase timings are the in-tree source of truth.

The release profile matches Partty's (`strip`, fat LTO, one codegen unit).
Re-measuring it on the same machine left steady-state phase timings unchanged
within noise (build ~0.63–0.68 ms, total ~1.29–1.35 ms across nine summaries);
the measurable effects are a smaller binary (~4.23 MB vs ~4.68 MB) and slightly
faster cold code. A `-C target-cpu=native` build measured the same. The earlier
numbers were already an `opt-level = 3` release build, so LTO is not a hidden
win for the renderer hot path.

## Ghostty bridge decisions

- Cell backgrounds come from `RenderState` cell styles, selection, and inverse
  flags, uploaded as a cols×rows bitmap with one grid-sized quad
  (`cols×cell_width` by `rows×cell_height`) so texels stay aligned with glyphs.
  Unstyled cells keep the pane clear. Explicit fills replace it with
  premultiplied color at `background-opacity` when `background-opacity-cells`
  is enabled; otherwise they are opaque. Selection and inverse stay opaque.
- Block glyphs are part of the same picture as the cell fill behind them. When
  that fill is translucent, the block rectangle uses the same alpha and replaces
  the fill (premultiplied, blending disabled). Normal text glyphs remain opaque,
  so text stays crisp while half-block art has no opaque/translucent seams.
  Block alpha is opaque for selection/inverse, opaque for explicit backgrounds
  when `background-opacity-cells` is disabled, and the surface opacity
  otherwise (including default cells).
- Single-codepoint cells use a cmap fast path (`GlyphCache::shape_simple`) and
  skip HarfBuzz. Multi-codepoint graphemes shape per cell with script inference
  and the same bold-face selection. Cross-cell runs and ligatures are a follow-up.
- Block elements and solid uniform-weight box lines draw as pixel rectangles
  in the text layer. Adjacent strokes share cell edges, independently of the
  font outline and baseline. Other line styles fall back to the glyph atlas.
- `freetype-load-flags = no-hinting` disables Swash outline hinting on DX12.
  Switching hinting clears both CPU and GPU glyph caches without changing
  the grid. The other FreeType-specific flags do not affect Swash.
- Underline/overline are drawn under glyphs and strikethrough over them,
  matching Ghostty's layer order.
- Block cursors are drawn before text and invert the cursor cell's glyph color;
  hollow/bar/underline cursors are overlays. This follows Ghostty's cursor
  ordering and Windows Terminal's cursor-part split.
- In multi-pane layouts, `unfocused-split-opacity` and `unfocused-split-fill`
  dim the completed inactive pane with a scissored overlay, matching Ghostty.
  `1` skips the overlay; the fill defaults to the pane's terminal background.
  This is separate from the swap chain's `background-opacity`. Floating
  panes replace underlying terminal content even with an acrylic backdrop.
- Multi-pane instances are pane-local. Their origin and transient zoom scale
  are draw constants; position and clip-only animation frames do not rebuild
  or upload cell instances. A pane font-size change rebuilds only that pane
  and uses the shared, size-keyed glyph atlas.

## Differences from Windows Terminal

- D3D12 instead of D3D11.
- `rustybuzz` + `swash` instead of DirectWrite/D2D.
- Separate R8 alpha and RGBA8 color atlases instead of one BGRA8 atlas.
- Float instance positions/sizes for the first version instead of packed 16-bit
  fields. Packing is a later optimization.
- Whole-page atlas uploads instead of subresource dirty rectangles.
- Frame fence wait runs before the next frame (not after Present) so PTY drain
  can overlap GPU work. The swap chain has three buffers, each with its own
  command allocator, command list, fence, instance slot, and background staging
  buffers; at most three frames are in flight.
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
| `background-blur-unfocused` | Keeps the backdrop active while the window is unfocused; defaults to `false` to let DWM skip the blur for inactive windows |
| `background-opacity` | Tint/clear opacity, `0.0..=1.0`. `1.0` is opaque, so the material is only visible below `1.0` |
| `background-opacity-cells` | Applies the backdrop opacity to explicit cell backgrounds and their block glyphs; defaults to `false` |
| `background` | Tint color, unless `MINA_ACRYLIC_TINT` overrides it |

`MINA_ACRYLIC`, `MINA_ACRYLIC_KEEP_UNFOCUSED`, `MINA_BACKGROUND_OPACITY`, and
`MINA_ACRYLIC_TINT` remain as development overrides and take precedence over
the file.

- Swap chain: `CreateSwapChainForComposition` with
  `DXGI_ALPHA_MODE_PREMULTIPLIED`, hosted by a DirectComposition visual. The
  opaque path keeps `CreateSwapChainForHwnd` with `DXGI_ALPHA_MODE_IGNORE`.
- Material: `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE,
  DWMSBT_TRANSIENTWINDOW)` (Windows 11 22H2+). The system backdrop covers the
  client area, so the DWM frame is not extended. Extending it with `-1`
  margins makes DWM draw the native caption buttons over the borderless client
  area; `DwmExtendFrameIntoClientArea` is called with zero margins instead.
  Windows 10 falls back to `SetWindowCompositionAttribute` with
  `ACCENT_ENABLE_ACRYLICBLURBEHIND`; on current Windows 11 builds that accent
  renders opaque black under a DirectComposition window, so it must stay the
  fallback.
- Inactive windows: DWM replaces a system backdrop with a solid fallback color
  while the window is unfocused, which saves GPU blur work. With
  `background-blur-unfocused = true`, a window subclass intercepts
  `WM_NCACTIVATE` and returns `TRUE`, keeping the non-client area active so the
  backdrop survives. It is off by default.
- Tint: the terminal background is written into the swap chain, not the accent
  policy. The clear color is `tint * opacity` with alpha `opacity`, which is
  already premultiplied. The cell background pass replaces explicit fills
  before glyphs blend over the result.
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
| `MINA_ACRYLIC_KEEP_UNFOCUSED` | keeps the backdrop while unfocused |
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
- Retargeting: `Terminal::cursor_positioned_by_client` counts CUP/HVP and VPA.
  The first visible move starts a bounded coalescing window. Repeated commands
  neither restart that window nor start one if the cursor stays put.
- Draw order: cell-background layer, trail, then glyphs and overlay cursors.
  The PSO blends premultiplied `ONE`/`INV_SRC_ALPHA`, which also matches the
  acrylic composition swap chain.
- Scheduling: `Renderer::next_frame_deadline` returns the next animation frame
  (paced by `set_frame_interval`, which the host sets from the monitor refresh
  rate) or the debounce deadline. `app.rs` merges it with scroll momentum
  wake-ups.
- Animation frames skip the cell rebuild: `Renderer::render_frame` reuses the
  instances when `Session::render_generation` is unchanged, and
  `render_panes` reuses per-pane cached geometry. Resize, font, and config
  changes invalidate the caches.
- Resets: surface or cell size changes and user viewport scrolls. Changing
  the focused pane or its rectangle also drops the previous trail by default.
  Only the focused pane emits cursor geometry. Its trail uses its pane clip,
  except during an opt-in handoff between focused terminals: the renderer
  retargets from the previous visible cursor and draws across the workspace
  above panes. This works within a tab and across tabs.
- Windows' "Show animations in Windows" off disables the trail, like Partty's
  `prefers-reduced-motion`.

### Wiring into config

`CursorTrailOptions` is built from the file at startup and on reload. It is
disabled by default, like Kitty. The parser is in `config/cursor_trail.rs`:

| Key | Kitty option | Field | Value |
|---|---|---|---|
| `cursor-trail` | `cursor_trail` | `stationary` | milliseconds; `0` disables |
| `cursor-trail-decay` | `cursor_trail_decay` | `decay` | `FAST SLOW` seconds, `parse_decay` (default `0.1 0.4`) |
| `cursor-trail-start-threshold` | `cursor_trail_start_threshold` | `start_threshold` | `N` or `X Y` cells, `parse_start_threshold` (default `2`) |
| `cursor-trail-color` | `cursor_trail_color` | `color` | `none` or a color, `parse_color` (default `none` = cursor color) |
| `cursor-trail-terminal-hopping` | — | `terminal_hopping` | `true` carries an enabled trail between focused terminals, including across tabs (default `false`) |

The renderer applies the development overrides last:
`MINA_CURSOR_TRAIL`, `MINA_CURSOR_TRAIL_DECAY`,
`MINA_CURSOR_TRAIL_START_THRESHOLD`, and `MINA_CURSOR_TRAIL_COLOR`, with the
same value syntax (the duration environment override takes bare milliseconds).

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
- Kitty-style cursor trail
- Borderless window with an invisible drag band, Alt+Shift+drag anywhere,
  resize, monitor movement, maximize/restore, and the system menu
- Rounded shell panels, single-line labels, backdrop effects, and command-island geometry

## Not yet implemented

- Command-island view state (palette, settings, theme, find), morph
  animation, and focus/overlay routing
- Visible tab chrome, window controls, and shell accessibility
- Selection gestures and search highlights
- Underline variants (double, curly, dotted, dashed)
- Atlas eviction and dirty-rect atlas uploads
- Cross-cell run shaping and ligatures
- Double-buffered instance heaps / frame-latency waitable Present
- Kitty graphics image rendering
- IME preedit rendering and candidate-window placement
- DPI/font-size changes after startup
- macOS Metal and Linux OpenGL/GTK backends

## Validation

```powershell
cargo run --bin mina
$env:MINA_DX12_DEBUG = "1"; cargo run --bin mina
$env:MINA_RENDER_DEBUG = "1"; cargo run --bin mina
$env:MINA_RENDER_CACHE = "0"; cargo run --bin mina
```

The window should show the live ConPTY shell prompt. Type a command and resize
the window to exercise keyboard input, terminal/PTY resize, swap-chain
recreation, and the text viewport.

An ASCII repaint flood is not enough to validate the renderer. Also check paths
that use cell backgrounds, palette/RGB colors, underline, box drawing, wide
cells, and the alternate screen:

- `ls` from `$HOME` (directories carry a blue background in PowerShell),
- `fd --color=always` and `git log --color=always --graph`,
- `git log --stat | less -R`, `nvim`, or another alternate-screen TUI such as
  `opencode`.

For each, force redraws without changing content (focus change, window
uncover, or `RedrawWindow`) and resize/maximize the window. Cached frames must
redraw the full content from every back-buffer slot; blank cells or a rotating
older snapshot mean instances were not uploaded into the slot being recorded.
