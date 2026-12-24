#version 450

// Teal Linux pane-composite pixel shader.
//
// Port of the DX12 `composite_ps.hlsl` math. The isolated layer is combined
// with the saved backdrop (and optionally its blurred copy) inside the rounded
// coverage mask. The strength == 0 path outputs premultiplied content for the
// fixed-function ONE / INV_SRC_ALPHA blend used by the layer-only pipeline.

layout(push_constant) uniform Push {
    vec4 rect;
    vec4 radii;
    vec2 positionScale;
    float strength;
    float inverseBlurScale;
    uint hasLayer;
    float opacity;
    vec2 blurLastCenter;
    vec4 layerDim;
    uint srgbTarget;
    float borderR;
    float borderG;
    float borderB;
    vec4 windowClear;
    vec4 widths; // left, top, right, bottom
} pc;

layout(binding = 0) uniform sampler2D belowTex;
layout(binding = 1) uniform sampler2D layerTex;
layout(binding = 2) uniform sampler2D filteredTex;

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

// SRGB attachments are decoded by the sampler; UNORM ones keep sRGB bytes.
vec3 to_linear(vec3 c) {
    return pc.srgbTarget != 0u ? c : srgb_to_linear(c);
}

float rounded_mask_distance(vec2 local, vec2 size, vec4 radii) {
    vec2 halfSize = size * 0.5;
    vec2 p = local - halfSize;
    float radius = (p.x < 0.0)
        ? ((p.y < 0.0) ? radii.x : radii.w)
        : ((p.y < 0.0) ? radii.y : radii.z);
    radius = min(radius, min(halfSize.x, halfSize.y));
    vec2 q = abs(p) - halfSize + radius;
    return length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
}

void main() {
    ivec2 pixel = ivec2(gl_FragCoord.xy);
    vec2 local = gl_FragCoord.xy - pc.rect.xy;
    float edge = rounded_mask_distance(local, pc.rect.zw, pc.radii);
    float coverage = clamp(0.5 - edge, 0.0, 1.0);

    vec4 content = vec4(0.0);
    if (pc.hasLayer != 0u) {
        content = texelFetch(layerTex, pixel, 0);
        // Match the direct tile overlay, including its contribution to alpha.
        if (pc.hasLayer == 2u)
            content = content * (1.0 - pc.layerDim.a) + pc.layerDim;
        else
            content.rgb = content.rgb * (1.0 - pc.layerDim.a) + pc.layerDim.rgb * content.a;
        if (any(greaterThan(pc.widths, vec4(0.0)))) {
            vec3 color = vec3(pc.borderR, pc.borderG, pc.borderB);
            if (pc.srgbTarget != 0u) color = srgb_to_linear(color);
            vec2 size = pc.rect.zw - pc.widths.xy - pc.widths.zw;
            vec4 inset = min(pc.widths.xzzx, pc.widths.yyww);
            float stroke = any(lessThanEqual(size, vec2(0.0))) ? 1.0 :
                clamp(rounded_mask_distance(local - pc.widths.xy, size, max(pc.radii - inset, 0.0)) + 0.5, 0.0, 1.0);
            content = mix(content, vec4(color, 1.0), stroke);
        }
        if (pc.hasLayer == 2u) {
            vec4 base = pc.windowClear;
            if (pc.opacity < 1.0)
                base = texelFetch(belowTex, pixel, 0);
            outColor = mix(base, content, coverage * pc.opacity);
            return;
        }
        content *= pc.opacity;
        // The layer-only pipeline uses fixed-function premultiplied blending.
        if (pc.strength == 0.0) {
            outColor = content * coverage;
            return;
        }
    }

    vec4 original = texelFetch(belowTex, pixel, 0);
    original.rgb = to_linear(original.rgb);
    vec4 background = original;
    if (pc.strength > 0.0) {
        ivec2 size = textureSize(filteredTex, 0);
        vec2 center = clamp(gl_FragCoord.xy * pc.inverseBlurScale,
                            vec2(0.5), pc.blurLastCenter);
        vec4 filtered = texture(filteredTex, center / vec2(size));
        background.rgb = mix(original.rgb, to_linear(filtered.rgb), pc.strength);
        background.a = mix(original.a, filtered.a, pc.strength);
    }
    background = content + background * (1.0 - content.a);
    vec4 result = mix(original, background, coverage);
    if (pc.srgbTarget == 0u) {
        result.rgb = linear_to_srgb(max(result.rgb, vec3(0.0)));
    }
    outColor = result;
}
