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
    float padding0;
    float4 fill;
    float4 border;
};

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

    float4 color = fill;
    if (borderWidth > 0.0)
    {
        float inner = saturate(0.5 - (distance + borderWidth));
        color = lerp(border, fill, inner);
    }

    // Premultiplied output; coverage modulates both color and alpha.
    return float4(color.rgb * coverage, color.a * coverage);
}
