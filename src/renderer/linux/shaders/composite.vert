#version 450

// Teal Linux pane-composite vertex shader.
//
// One draw covers the pane rectangle. Six vertices come from gl_VertexIndex in
// the same TL, TR, BR, BR, BL, TL order as the other quad passes. The fragment
// shader works in surface pixel coordinates, so no varyings are needed here.

layout(push_constant) uniform Push {
    vec4 rect;             // x, y, width, height in surface pixels
    vec4 radii;            // top-left, top-right, bottom-right, bottom-left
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
    vec4 widths;
} pc;

void main() {
    float cornerX = (gl_VertexIndex == 1 || gl_VertexIndex == 2 || gl_VertexIndex == 3) ? 1.0 : 0.0;
    float cornerY = (gl_VertexIndex == 2 || gl_VertexIndex == 3 || gl_VertexIndex == 4) ? 1.0 : 0.0;
    vec2 pixel = pc.rect.xy + vec2(cornerX, cornerY) * pc.rect.zw;
    gl_Position = vec4(pixel * pc.positionScale + vec2(-1.0, -1.0), 0.0, 1.0);
}
