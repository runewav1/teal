#version 450

// Teal Linux text vertex shader.
//
// One instance is one glyph or solid-color quad. Six vertices are generated
// from gl_VertexIndex, so no vertex/index buffer is needed. The instance
// attributes are bound at instance rate from the shared instance buffer.
//
// Vulkan clip-space Y points down, so the CPU supplies positionScale as
// (2/width, 2/height) and the final NDC position is transl(y) = pixel * scale
// + (-1, -1).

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

layout(location = 0) in vec2 inPosition;
layout(location = 1) in vec2 inSize;
layout(location = 2) in vec4 inUv;
layout(location = 3) in vec4 inColor;

layout(location = 0) out vec2 vUv;
layout(location = 1) flat out vec4 vColor;

void main() {
    // Triangle strip order expressed as six vertices: TL, TR, BR, BR, BL, TL.
    float cornerX = (gl_VertexIndex == 1 || gl_VertexIndex == 2 || gl_VertexIndex == 3) ? 1.0 : 0.0;
    float cornerY = (gl_VertexIndex == 2 || gl_VertexIndex == 3 || gl_VertexIndex == 4) ? 1.0 : 0.0;
    vec2 corner = vec2(cornerX, cornerY);

    // Mode 3 fills the pane scissor (dim overlay). Mode 5 extends edge cells
    // into the padding, so both ignore the instance quad and cover the scissor.
    vec2 ndc;
    if (pc.atlasMode == 3u || pc.atlasMode == 5u) {
        ndc = corner * vec2(2.0, 2.0) + vec2(-1.0, -1.0);
    } else {
        vec2 pixel = (inPosition + corner * inSize) * pc.drawScale + pc.drawOrigin;
        ndc = pixel * pc.positionScale + vec2(-1.0, -1.0);
    }

    gl_Position = vec4(ndc, 0.0, 1.0);
    vUv = mix(inUv.xy, inUv.zw, corner);
    vColor = inColor;
}
