// Filter premultiplied color and alpha together, then replace the original
// backdrop only within the effect mask.
cbuffer Composite : register(b0)
{
    float4 rect;
    float4 radii;
    float2 positionScale;
    float strength;
    float radius;
    float hasLayer;
    float3 padding;
    float4 layerDim;
};

Texture2D<float4> below : register(t0);
Texture2D<float4> layer : register(t1);
SamplerState linearClamp : register(s0);

float4 blur(float2 pixel)
{
    // Five-tap binomial weights per axis. Keep the existing floating-pane kernel.
    const float weights[5] = {1.0, 4.0, 6.0, 4.0, 1.0};
    float2 inverseSize = float2(positionScale.x, -positionScale.y) * 0.5;
    float4 color = 0.0;
    [unroll]
    for (int y = 0; y < 5; ++y)
    {
        [unroll]
        for (int x = 0; x < 5; ++x)
        {
            float2 offset = float2(x - 2, y - 2) * (radius * 0.5);
            color += below.SampleLevel(linearClamp, (pixel + offset) * inverseSize, 0)
                * (weights[x] * weights[y]);
        }
    }
    return color / 256.0;
}

float4 main(PSInput input) : SV_Target
{
    int2 pixel = int2(input.position.xy);
    float4 original = below.Load(int3(pixel, 0));
    float4 background = original;
    if (strength > 0.0 && radius > 0.0)
        background = lerp(original, blur(input.position.xy), strength);
    if (hasLayer > 0.0)
    {
        float4 content = layer.Load(int3(pixel, 0));
        content.rgb = content.rgb * (1.0 - layerDim.a) + layerDim.rgb * content.a;
        background = content + background * (1.0 - content.a);
    }
    return lerp(original, background, saturate(0.5 - rounded_mask_distance(input, radii)));
}
