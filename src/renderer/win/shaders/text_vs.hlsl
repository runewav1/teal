// Teal text vertex shader.
//
// One instance is one glyph or solid-color quad. The six vertices of the quad
// are generated from SV_VertexID, so no vertex or index buffer is needed.

cbuffer Constants : register(b0)
{
    float2 positionScale;
    uint atlasMode;
    uint overlayRgba;
    float2 drawOrigin;
    float drawScale;
};

struct VSInput
{
    uint vertexId : SV_VertexID;
    float2 position : POSITION;
    float2 size : SIZE;
    float4 uv : TEXCOORD0;
    float4 color : COLOR0;
};

struct PSInput
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    nointerpolation float4 color : COLOR0;
};

PSInput main(VSInput input)
{
    // Triangle strip order expressed as six vertices: TL, TR, BR, BR, BL, TL.
    float cornerX = (input.vertexId == 1 || input.vertexId == 2 || input.vertexId == 3) ? 1.0 : 0.0;
    float cornerY = (input.vertexId == 2 || input.vertexId == 3 || input.vertexId == 4) ? 1.0 : 0.0;
    float2 corner = float2(cornerX, cornerY);

    PSInput output;
    // Mode 3 fills the pane scissor (dim overlay). Mode 4 is a normal
    // instance quad sized to cols×rows cells so it stays grid-aligned.
    float2 position = (atlasMode == 3 || atlasMode == 5)
        ? corner * float2(2.0, -2.0)
        : ((input.position + corner * input.size) * drawScale + drawOrigin) * positionScale;
    output.position = float4(position + float2(-1.0, 1.0), 0.0, 1.0);
    output.uv = input.uv.xy + corner * (input.uv.zw - input.uv.xy);
    output.color = input.color;
    return output;
}
