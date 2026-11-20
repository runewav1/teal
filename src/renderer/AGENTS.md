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

1. `Terminal`/sample text is shaped by `font::GlyphCache`.
2. Each visible glyph becomes one `Instance` (position, size, UV, color).
3. Instances are grouped into batches keyed by `(AtlasKind, page)`.
4. New glyphs mark atlas pages dirty; whole pages are uploaded to D3D12.
5. One `DrawInstanced(6, count, 0, start)` per batch.
6. Alpha pages use mode 0 in the PS; RGBA emoji pages use mode 1.

The VS generates six quad corners from `SV_VertexID`, so there is no vertex or
index buffer. The instance buffer is a persistently allocated upload heap
resource.

## Differences from Windows Terminal

- D3D12 instead of D3D11.
- `rustybuzz` + `swash` instead of DirectWrite/D2D.
- Separate R8 alpha and RGBA8 color atlases instead of one BGRA8 atlas.
- Float instance positions/sizes for the first version instead of packed 16-bit
  fields. Packing is a later optimization.
- Whole-page atlas uploads instead of subresource dirty rectangles.
- Runtime shader compilation via `D3DCompile` (`d3dcompiler_47.dll`). Prebuilt
  DXIL should replace this once the shader set stabilizes.

## Not yet implemented

- Cell backgrounds / selection / cursor quads
- Underline, strikethrough, and box-drawing decorations
- Dirty-rectangle atlas uploads and atlas eviction
- Multi-surface rendering and GPU frame pacing beyond one wait per frame
- Live `Terminal::RenderState` input (the current line is a static sample)
- DPI/font-size changes after startup
- macOS Metal and Linux OpenGL/GTK backends

## Validation

```powershell
cargo run --bin mina
$env:MINA_DX12_DEBUG = "1"; cargo run --bin mina
```

The window should show `Mina — Hello, World! 你好 😀 é` with CJK fallback and a
color emoji. Resize the window to exercise swap-chain recreation and the text
viewport.
