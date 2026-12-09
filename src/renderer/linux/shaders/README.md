# Teal Linux Vulkan shaders

`text.vert` and `text.frag` are compiled to `text.vert.spv` and `text.frag.spv`
and embedded with `include_bytes!` by `src/renderer/linux/vulkan.rs`. There is
no build-time shader compiler dependency.

Generated with glslang from the `glslang-tools` package, validated with
`spirv-val` from `spirv-tools`:

```sh
cd src/renderer/linux/shaders
glslangValidator -V --target-env vulkan1.0 text.vert -o text.vert.spv
glslangValidator -V --target-env vulkan1.0 text.frag -o text.frag.spv
spirv-val --target-env vulkan1.0 text.vert.spv
spirv-val --target-env vulkan1.0 text.frag.spv
```

The push-constant block layout must stay in sync with `PushConstants` in
`src/renderer/linux/vulkan.rs`.
