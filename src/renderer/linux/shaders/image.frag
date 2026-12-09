#version 450

// Teal Linux terminal image pixel shader.
//
// The texture is R8G8B8A8_SRGB with CPU-premultiplied pixels, like the DX12
// image upload. Sampling returns linear premultiplied color; the output is
// blended with ONE / INV_SRC_ALPHA.

layout(push_constant) uniform Push {
    vec4 dstRect;
    vec4 srcRect;
    vec2 positionScale;
    vec2 texelSize;
    float alpha;
    uint srgbTarget;
} pc;

layout(binding = 1) uniform sampler2D imageSampler;

layout(location = 0) in vec2 vLocal;
layout(location = 1) flat in vec4 vSrc;
layout(location = 2) flat in vec2 vTexel;
layout(location = 3) flat in float vAlpha;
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
    vec2 source = vSrc.xy + (vLocal / pc.dstRect.zw) * vSrc.zw;
    // Keep linear filtering inside the source rectangle, including for
    // virtual placements that only use part of the image.
    source = clamp(source, vSrc.xy + vec2(0.5), vSrc.xy + vSrc.zw - vec2(0.5));
    vec4 color = texture(imageSampler, source * vTexel) * vAlpha;
    outColor = present(vec4(srgb_to_linear(color.rgb), color.a));
}
