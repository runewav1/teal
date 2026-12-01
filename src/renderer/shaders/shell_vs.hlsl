// Mina shell vertex shader.
//
// One panel is one quad generated from SV_VertexID. Panel geometry and colors
// arrive as root constants, so the shell needs no vertex or instance buffer.

cbuffer Panel : register(b0)
{
    float4 rect;          // x, y, width, height
    float4 radii;         // top-left, top-right, bottom-right, bottom-left
    float2 positionScale; // pixels -> clip space
    float borderWidth;
    float padding0;
    float4 fill;          // premultiplied
    float4 border;        // premultiplied
};

struct PSInput
{
    float4 position : SV_Position;
    float2 local : TEXCOORD0;
    nointerpolation float2 size : TEXCOORD1;
};

PSInput main(uint vertexId : SV_VertexID)
{
    // Six vertices: TL, TR, BR, BR, BL, TL.
    float cornerX = (vertexId == 1 || vertexId == 2 || vertexId == 3) ? 1.0 : 0.0;
    float cornerY = (vertexId == 2 || vertexId == 3 || vertexId == 4) ? 1.0 : 0.0;
    float2 corner = float2(cornerX, cornerY);

    PSInput output;
    float2 pixel = rect.xy + corner * rect.zw;
    output.position = float4(pixel * positionScale + float2(-1.0, 1.0), 0.0, 1.0);
    output.local = corner * rect.zw;
    output.size = rect.zw;
    return output;
}
