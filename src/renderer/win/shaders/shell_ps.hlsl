// Mina shell pixel shader.
//
// A rounded rectangle with per-corner radii and an optional inner border. The
// output is premultiplied and blended with ONE/INV_SRC_ALPHA, matching the
// acrylic composition swap chain and the cursor trail.

cbuffer Panel : register(b0)
{
    float4 rect;
    float4 radii;
    float2 positionScale;
    float borderWidth;
    float blurRadius;
    float4 fill;
    float4 border;
};

#ifdef COMPOSITE
Texture2D<float4> below : register(t0);
Texture2D<float4> layer : register(t1);
SamplerState linearClamp : register(s0);

float4 backdrop(float2 pixel, float4 original)
{
    if (blurRadius <= 0.0)
        return original;

    // Five-tap binomial weights in each axis. A single pass keeps small
    // overlays local and leaves the lower layers untouched outside the panel.
    const float weights[5] = {1.0, 4.0, 6.0, 4.0, 1.0};
    float2 inverseSize = float2(positionScale.x, -positionScale.y) * 0.5;
    float4 color = 0.0;
    [unroll]
    for (int y = 0; y < 5; ++y)
    {
        [unroll]
        for (int x = 0; x < 5; ++x)
        {
            float2 offset = float2(x - 2, y - 2) * (blurRadius * 0.5);
            color += below.SampleLevel(linearClamp, (pixel + offset) * inverseSize, 0)
                * (weights[x] * weights[y]);
        }
    }
    return color / 256.0;
}
#endif

struct PSInput
{
    float4 position : SV_Position;
    float2 local : TEXCOORD0;
    nointerpolation float2 size : TEXCOORD1;
};

float rounded_rect_distance(float2 p, float2 halfSize, float radius)
{
    float2 q = abs(p) - halfSize + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

float4 main(PSInput input) : SV_Target
{
    float2 halfSize = input.size * 0.5;
    float2 p = input.local - halfSize;

    // Pick the radius for this quadrant. The island uses square top corners
    // and rounded bottom corners.
    float radius = (p.x < 0.0)
        ? ((p.y < 0.0) ? radii.x : radii.w)
        : ((p.y < 0.0) ? radii.y : radii.z);
    radius = min(radius, min(halfSize.x, halfSize.y));

    float distance = rounded_rect_distance(p, halfSize, radius);

    // One-pixel antialiased outer edge.
    float coverage = saturate(0.5 - distance);

#ifdef COMPOSITE
    int2 pixel = int2(input.position.xy);
    float4 original = below.Load(int3(pixel, 0));
    float4 background = backdrop(input.position.xy, original);
    if (fill.a > 0.0) // An isolated terminal layer, rather than a shell backdrop.
    {
        float4 content = layer.Load(int3(pixel, 0));
        // Dim the foreground layer only, including its tint. Fully
        // transparent pixels must still leave the lower layer untouched.
        content.rgb = content.rgb * (1.0 - border.a) + border.rgb * content.a;
        background = content + background * (1.0 - content.a);
    }
    return lerp(original, background, coverage);
#else
    float4 color = fill;
    if (borderWidth > 0.0)
    {
        float inner = saturate(0.5 - (distance + borderWidth));
        color = lerp(border, fill, inner);
    }

    // Premultiplied output; coverage modulates both color and alpha.
    return float4(color.rgb * coverage, color.a * coverage);
#endif
}
