#version 450

// Teal Linux cursor trail vertex shader.
//
// The trail is one arbitrary quadrilateral (it may be sheared or concave) in
// Kitty's corner order: 0 = (right, top), 1 = (right, bottom),
// 2 = (left, bottom), 3 = (left, top). Draw the triangles (0, 1, 2) and
// (0, 2, 3), exactly like the DX12 `trail_vs.hlsl`.

layout(push_constant) uniform Push {
    vec4 corners01;    // x0, y0, x1, y1 in pixels
    vec4 corners23;    // x2, y2, x3, y3 in pixels
    vec4 cursorRect;   // left, top, right, bottom in pixels
    vec4 color;        // premultiplied rgb * opacity, opacity
    vec2 positionScale;
    vec2 padding;
    uint srgbTarget;
    uint pad;
} pc;

const uint indices[6] = uint[6](0u, 1u, 2u, 0u, 2u, 3u);

void main() {
    vec2 corners[4] = vec2[4](pc.corners01.xy, pc.corners01.zw, pc.corners23.xy, pc.corners23.zw);
    vec2 position = corners[indices[gl_VertexIndex]];
    gl_Position = vec4(position * pc.positionScale + vec2(-1.0, -1.0), 0.0, 1.0);
}
