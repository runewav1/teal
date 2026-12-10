#version 450

// Teal Linux backdrop-blur pixel shader.
//
// Port of the DX12 `backdrop_blur_ps.hlsl`: a 2x/4x box downsample followed by
// separable gaussian pairs. Each bilinear lookup combines two adjacent
// coefficients, so each pass reads one axis at a time.

layout(push_constant) uniform Push {
    vec4 rect;
    vec2 positionScale;
    vec2 inverseSourceSize;
    vec2 lastCenter;
    vec2 axis;
    float sourceScale;
    float centerWeight;
    float pairCount;
    uint pad;
    vec4 pairs[4];
} pc;

layout(binding = 1) uniform sampler2D sourceTex;

layout(location = 0) out vec4 outColor;

vec4 sample_pixel(vec2 pixel) {
    return texture(sourceTex, clamp(pixel, vec2(0.5), pc.lastCenter) * pc.inverseSourceSize);
}

void main() {
    vec2 pixel = gl_FragCoord.xy;
    if (pc.sourceScale == 2.0) {
        outColor = sample_pixel(pixel * 2.0); // Bilinear at the center of a 2x2 box.
        return;
    }
    if (pc.sourceScale == 4.0) {
        pixel *= 4.0;
        outColor = 0.25 * (sample_pixel(pixel + vec2(-1.0, -1.0))
                         + sample_pixel(pixel + vec2( 1.0, -1.0))
                         + sample_pixel(pixel + vec2(-1.0,  1.0))
                         + sample_pixel(pixel + vec2( 1.0,  1.0)));
        return;
    }

    vec4 color = sample_pixel(pixel) * pc.centerWeight;
    for (int i = 0; i < int(pc.pairCount); ++i) {
        vec4 packed = pc.pairs[i / 2];
        vec2 pair = (i % 2 == 0) ? packed.xy : packed.zw;
        vec2 offset = pc.axis * pair.x;
        color += (sample_pixel(pixel - offset) + sample_pixel(pixel + offset)) * pair.y;
    }
    outColor = color;
}
