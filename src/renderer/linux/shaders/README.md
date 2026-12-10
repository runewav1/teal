# Teal Linux Vulkan shaders

The GLSL sources in this directory are compiled to checked-in SPIR-V and
embedded with `include_bytes!` by `src/renderer/linux/vulkan.rs`. There is no
build-time shader compiler dependency.

| Source | Output | Used by |
|---|---|---|
| `text.vert` / `text.frag` | `text.vert.spv` / `text.frag.spv` | glyphs, solids, cell backgrounds |
| `image.vert` / `image.frag` | `image.vert.spv` / `image.frag.spv` | Kitty image quads |
| `trail.vert` / `trail.frag` | `trail.vert.spv` / `trail.frag.spv` | cursor trail |
| `blur.vert` / `blur.frag` | `blur.vert.spv` / `blur.frag.spv` | backdrop downsample and separable blur |
| `composite.vert` / `composite.frag` | `composite.vert.spv` / `composite.frag.spv` | rounded pane mask and layer composition |

Generated with glslang from the `glslang-tools` package, validated with
`spirv-val` from `spirv-tools`:

```sh
cd src/renderer/linux/shaders
glslangValidator -V --target-env vulkan1.0 text.vert -o text.vert.spv
glslangValidator -V --target-env vulkan1.0 text.frag -o text.frag.spv
glslangValidator -V --target-env vulkan1.0 image.vert -o image.vert.spv
glslangValidator -V --target-env vulkan1.0 image.frag -o image.frag.spv
glslangValidator -V --target-env vulkan1.0 trail.vert -o trail.vert.spv
glslangValidator -V --target-env vulkan1.0 trail.frag -o trail.frag.spv
glslangValidator -V --target-env vulkan1.0 blur.vert -o blur.vert.spv
glslangValidator -V --target-env vulkan1.0 blur.frag -o blur.frag.spv
glslangValidator -V --target-env vulkan1.0 composite.vert -o composite.vert.spv
glslangValidator -V --target-env vulkan1.0 composite.frag -o composite.frag.spv
spirv-val --target-env vulkan1.0 text.vert.spv
spirv-val --target-env vulkan1.0 text.frag.spv
spirv-val --target-env vulkan1.0 image.vert.spv
spirv-val --target-env vulkan1.0 image.frag.spv
spirv-val --target-env vulkan1.0 trail.vert.spv
spirv-val --target-env vulkan1.0 trail.frag.spv
spirv-val --target-env vulkan1.0 blur.vert.spv
spirv-val --target-env vulkan1.0 blur.frag.spv
spirv-val --target-env vulkan1.0 composite.vert.spv
spirv-val --target-env vulkan1.0 composite.frag.spv
```

The push-constant block layouts must stay in sync with `PushConstants`,
`ImagePushConstants`, `TrailPushConstants`, `BlurPushConstants`, and
`CompositePushConstants` in `src/renderer/linux/vulkan.rs`. The image pass
reuses the text pipeline layout and its two-sampler descriptor layout; the
trail pass has its own descriptor-free pipeline layout. The text, image, trail,
and layer-only composite passes use `ONE` / `INV_SRC_ALPHA` blending for
premultiplied output; the blur pass and the full composite pass in the fragment
source do all their blending themselves.
