#version 450

// Teal Linux text pixel shader.
//
// Modes mirror the Direct3D 12 shader:
//   0 - R8 coverage atlas, tinted by the instance color
//   1 - RGBA color atlas (color emoji), instance alpha only
//   2 - solid instance color
//   3 - full-scissor overlay color packed in overlayRgba
//   4 - cell-color texture replacing pixels (grid-aligned quad)
//   5 - cell-color texture with padding extension (full-scissor quad)
//
// Instance colors are configured sRGB values. The swapchain attachment is
// normally an sRGB format, so colors are decoded to linear before output and
// the hardware encodes them on write. When the surface is UNORM the shader
// encodes explicitly to keep the same appearance.

layout(push_constant) uniform Push {
    vec2 positionScale;
    uint atlasMode;
    uint overlayRgba;
    vec2 drawOrigin;
    float drawScale;
    uint paddingExtend;
    vec2 cellSize;
    uvec2 gridSize;
    uint scrollOffset;
    uint useLinear;
    uint srgbTarget;
    uint cellOriginY;
} pc;

layout(binding = 0) uniform sampler2D atlasNearest;
layout(binding = 1) uniform sampler2D atlasLinear;

layout(location = 0) in vec2 vUv;
layout(location = 1) flat in vec4 vColor;
layout(location = 0) out vec4 outColor;

vec3 srgb_to_linear(vec3 c) {
    vec3 low = c / 12.92;
    vec3 high = pow((c + 0.055) / 1.055, vec3(2.4));
    vec3 low_mask = vec3(1.0) - step(vec3(0.04045), c);
    return mix(high, low, low_mask);
}

vec3 linear_to_srgb(vec3 c) {
    vec3 low = c * 12.92;
    vec3 high = 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055;
    vec3 low_mask = vec3(1.0) - step(vec3(0.0031308), c);
    return mix(high, low, low_mask);
}

vec4 present(vec4 linear_color) {
    if (pc.srgbTarget != 0u) {
        return linear_color;
    }
    return vec4(linear_to_srgb(max(linear_color.rgb, vec3(0.0))), linear_color.a);
}

void main() {
    if (pc.atlasMode == 2u) {
        outColor = present(vec4(srgb_to_linear(vColor.rgb), vColor.a));
        return;
    }
    if (pc.atlasMode == 3u) {
        vec4 overlay = unpackUnorm4x8(pc.overlayRgba);
        outColor = present(vec4(srgb_to_linear(overlay.rgb), overlay.a));
        return;
    }
    if (pc.atlasMode == 4u || pc.atlasMode == 5u) {
        // These modes replace pixels; the opaque pipeline disables blending so
        // an explicit fill does not compound the pane clear's opacity.
        vec4 cell;
        if (pc.atlasMode == 5u) {
            vec2 grid = (gl_FragCoord.xy - pc.drawOrigin) / (pc.drawScale * pc.cellSize);
            float top = float(pc.scrollOffset) / pc.cellSize.y;
            float bottom = top + float(pc.gridSize.y);
            if ((grid.y < top && (pc.paddingExtend & 1u) == 0u)
                || (grid.y >= bottom && (pc.paddingExtend & 2u) == 0u)) {
                discard;
            }
            ivec2 edge_cell = clamp(
                ivec2(floor(grid)),
                ivec2(0, int(floor(top))),
                ivec2(int(pc.gridSize.x) - 1, int(ceil(bottom)) - 1));
            edge_cell.y += int(pc.cellOriginY);
            cell = texelFetch(atlasNearest, edge_cell, 0);
        } else {
            cell = texture(atlasNearest, vUv);
        }
        if (cell.a == 0.0) {
            discard; // Default background: leave the pane's tint in place.
        }
        float opacity = cell.a == 1.0 ? 1.0 : uintBitsToFloat(pc.overlayRgba);
        outColor = present(vec4(cell.rgb * opacity, opacity));
        return;
    }

    // Preserve native glyph masks for the settled grid; interpolate coverage
    // only during the fractional zoom preview.
    vec4 glyph_sample = pc.useLinear == 0u
        ? texture(atlasNearest, vUv)
        : texture(atlasLinear, vUv);

    if (pc.atlasMode == 0u) {
        outColor = present(vec4(srgb_to_linear(vColor.rgb), glyph_sample.r * vColor.a));
        return;
    }

    // Color glyphs keep their own colors; only the instance alpha (faint)
    // applies.
    outColor = present(vec4(glyph_sample.rgb, glyph_sample.a * vColor.a));
}
