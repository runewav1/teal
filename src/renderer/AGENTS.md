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
| `dx12/text.rs` | root signature, PSO, atlas textures, instance buffer, batches |
| `shaders/text_vs.hlsl` | quad expansion from `SV_VertexID` and pixel-to-NDC transform |
| `shaders/text_ps.hlsl` | R8 coverage / RGBA color atlas sampling and blending |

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

## Implemented

- Live ConPTY output through `Terminal` and `RenderState`
- Keyboard input through `winit_bridge` and `key_encode`
- Focus reporting when mode 1004 is enabled
- Cell backgrounds, selection/inverse colors
- Glyphs, CJK/emoji fallback, color emoji
- Underline/overline/strikethrough (solid single-line forms)
- Block, hollow-block, bar, and underline cursors

## Not yet implemented

- Mouse input encoding from winit
- Clipboard paste and IME/preedit
- Selection gestures and search highlights
- Underline variants (double, curly, dotted, dashed)
- Cell-color bitmap upload, atlas eviction, dirty-rect uploads
- Cross-cell run shaping and ligatures
- Kitty graphics image rendering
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
