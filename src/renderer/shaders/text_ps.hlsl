// Mina text pixel shader.
//
// atlasMode 0 samples an R8 coverage atlas; atlasMode 1 samples an RGBA color
// atlas (color emoji). The output is straight alpha blended by the pipeline.

cbuffer Constants : register(b0)
{
    float2 positionScale;
    uint atlasMode;
    uint overlayRgba;
    float2 drawOrigin;
    float drawScale;
};

Texture2D<float4> glyphAtlas : register(t0);
SamplerState glyphSampler : register(s0);

struct PSInput
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    nointerpolation float4 color : COLOR0;
};

float4 main(PSInput input) : SV_Target
{
    if (atlasMode == 2)
    {
        return input.color;
    }
    if (atlasMode == 3)
    {
        return float4((overlayRgba >> uint4(0, 8, 16, 24)) & 255u) / 255.0;
    }
    if (atlasMode == 4)
    {
        // Cell-color bitmap: t0 is rebound to the cols×rows bg texture.
        return glyphAtlas.Sample(glyphSampler, input.uv);
    }

    float4 sample = glyphAtlas.Sample(glyphSampler, input.uv);

    if (atlasMode == 0)
    {
        return float4(input.color.rgb, sample.r * input.color.a);
    }

    // Color glyphs keep their own colors; only the instance alpha (faint)
    // applies.
    return float4(sample.rgb, sample.a * input.color.a);
}
