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
        // Mode 4 replaces pixels in the premultiplied surface. Blending an
        // explicit fill over the pane clear would compound their opacity.
        float4 cell = glyphAtlas.Sample(glyphSampler, input.uv);
        if (cell.a == 0.0)
            discard; // Default background: leave the pane's tint in place.
        float opacity = cell.a == 1.0 ? 1.0 : asfloat(overlayRgba);
        return float4(cell.rgb * opacity, opacity);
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
