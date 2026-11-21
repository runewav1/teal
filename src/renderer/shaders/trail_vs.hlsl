// Mina cursor trail vertex shader.
//
// The trail is one arbitrary quadrilateral (it may be sheared or concave) in
// Kitty's corner order: 0 = (right, top), 1 = (right, bottom),
// 2 = (left, bottom), 3 = (left, top). Kitty draws it as a triangle fan from
// corner 0, which is the triangles (0, 1, 2) and (0, 2, 3).

cbuffer Trail : register(b0)
{
    float4 corners01;    // x0, y0, x1, y1 in pixels
    float4 corners23;    // x2, y2, x3, y3 in pixels
    float4 cursorRect;   // left, top, right, bottom in pixels
    float4 color;        // premultiplied rgb * opacity, opacity
    float2 positionScale;
    float2 padding;
};

float4 main(uint vertexId : SV_VertexID) : SV_Position
{
    static const uint indices[6] = { 0, 1, 2, 0, 2, 3 };
    float2 corners[4] = { corners01.xy, corners01.zw, corners23.xy, corners23.zw };
    float2 position = corners[indices[vertexId]];
    return float4(position * positionScale + float2(-1.0, 1.0), 0.0, 1.0);
}
