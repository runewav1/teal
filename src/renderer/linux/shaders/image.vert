#version 450

// Teal Linux terminal image vertex shader.
//
// One draw is one padded quad. Six vertices come from gl_VertexIndex, matching
// the DX12 `quad_vs` corner order TL, TR, BR, BR, BL, TL. The destination and
// source rectangles arrive in the push-constant block, the same convention as
// `text.vert`.

layout(push_constant) uniform Push {
    vec4 dstRect;      // x, y, width, height in surface pixels
    vec4 srcRect;      // x, y, width, height in texture pixels
    vec2 positionScale;
    vec2 texelSize;
    float alpha;
    uint srgbTarget;
} pc;

layout(location = 0) out vec2 vLocal;
layout(location = 1) flat out vec4 vSrc;
layout(location = 2) flat out vec2 vTexel;
layout(location = 3) flat out float vAlpha;

void main() {
    float cornerX = (gl_VertexIndex == 1 || gl_VertexIndex == 2 || gl_VertexIndex == 3) ? 1.0 : 0.0;
    float cornerY = (gl_VertexIndex == 2 || gl_VertexIndex == 3 || gl_VertexIndex == 4) ? 1.0 : 0.0;
    vec2 corner = vec2(cornerX, cornerY);

    vLocal = corner * pc.dstRect.zw;
    vec2 pixel = pc.dstRect.xy + vLocal;
    gl_Position = vec4(pixel * pc.positionScale + vec2(-1.0, -1.0), 0.0, 1.0);
    vSrc = pc.srcRect;
    vTexel = pc.texelSize;
    vAlpha = pc.alpha;
}
