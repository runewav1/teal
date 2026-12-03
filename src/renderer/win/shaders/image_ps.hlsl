cbuffer Image : register(b0)
{
    float4 destRect;       // x, y, width, height in surface pixels
    float4 sourceRect;     // x, y, width, height in texture pixels
    float2 positionScale; // used by the shared quad vertex shader
    float2 texelSize;
};

Texture2D<float4> image : register(t0);
SamplerState imageSampler : register(s0);

struct PSInput
{
    float4 position : SV_Position;
    float2 local : TEXCOORD0;
    nointerpolation float2 size : TEXCOORD1;
};

float4 main(PSInput input) : SV_Target
{
    float2 source = sourceRect.xy + (input.local / input.size) * sourceRect.zw;
    // Keep linear filtering inside the source rectangle, including for
    // virtual placements that only use part of the image.
    source = clamp(source, sourceRect.xy + 0.5, sourceRect.xy + sourceRect.zw - 0.5);
    return image.SampleLevel(imageSampler, source * texelSize, 0);
}
