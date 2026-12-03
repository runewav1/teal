cbuffer Blur : register(b0)
{
    float4 rect;
    float4 radii;
    float2 positionScale;
    float2 inverseSourceSize;
    float2 lastCenter;
    float2 axis;
    float sourceScale;
    float centerWeight;
    float pairCount;
    float padding;
    float4 pairs[4]; // Two (offset, weight) pairs per register.
};

Texture2D<float4> source : register(t0);
SamplerState linearClamp : register(s0);

float4 sample_pixel(float2 pixel)
{
    return source.SampleLevel(linearClamp, clamp(pixel, 0.5, lastCenter) * inverseSourceSize, 0);
}

float4 main(PSInput input) : SV_Target
{
    float2 pixel = input.position.xy;
    if (sourceScale == 2.0)
        return sample_pixel(pixel * 2.0); // Bilinear at the center of a 2x2 box.
    if (sourceScale == 4.0)
    {
        pixel *= 4.0;
        return 0.25 * (sample_pixel(pixel + float2(-1.0, -1.0))
                     + sample_pixel(pixel + float2( 1.0, -1.0))
                     + sample_pixel(pixel + float2(-1.0,  1.0))
                     + sample_pixel(pixel + float2( 1.0,  1.0)));
    }

    // Each bilinear lookup combines two adjacent Gaussian coefficients.
    float4 color = sample_pixel(pixel) * centerWeight;
    [loop]
    for (int i = 0; i < int(pairCount); ++i)
    {
        float4 packed = pairs[i / 2];
        float2 pair = (i % 2 == 0) ? packed.xy : packed.zw;
        float2 offset = axis * pair.x;
        color += (sample_pixel(pixel - offset) + sample_pixel(pixel + offset)) * pair.y;
    }
    return color;
}
