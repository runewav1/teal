#version 450

// Teal Linux backdrop-blur vertex shader.
//
// One draw covers a pixel rectangle in the filtered texture. Six vertices come
// from gl_VertexIndex, matching the other quad passes.

layout(push_constant) uniform Push {
    vec4 rect;              // x, y, width, height in filtered-texture pixels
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

void main() {
    float cornerX = (gl_VertexIndex == 1 || gl_VertexIndex == 2 || gl_VertexIndex == 3) ? 1.0 : 0.0;
    float cornerY = (gl_VertexIndex == 2 || gl_VertexIndex == 3 || gl_VertexIndex == 4) ? 1.0 : 0.0;
    vec2 pixel = pc.rect.xy + vec2(cornerX, cornerY) * pc.rect.zw;
    gl_Position = vec4(pixel * pc.positionScale + vec2(-1.0, -1.0), 0.0, 1.0);
}
