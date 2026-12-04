struct PSInput
{
    float4 position : SV_Position;
    float2 local : TEXCOORD0;
    nointerpolation float2 size : TEXCOORD1;
};

float rounded_mask_distance(PSInput input, float4 radii)
{
    float2 halfSize = input.size * 0.5;
    float2 p = input.local - halfSize;
    float radius = (p.x < 0.0)
        ? ((p.y < 0.0) ? radii.x : radii.w)
        : ((p.y < 0.0) ? radii.y : radii.z);
    radius = min(radius, min(halfSize.x, halfSize.y));
    float2 q = abs(p) - halfSize + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}

float shell_mask_distance(PSInput input, float4 radii, float2 shoulders)
{
    float body = rounded_mask_distance(input, radii);
    float radius = shoulders.x;
    if (radius <= 0.0)
        return body;
    float x = min(input.local.x, input.size.x - input.local.x);
    float y = input.local.y - shoulders.y;
    float outsideCircle = radius - length(float2(x + radius, y));
    // Overlap the body by one pixel to keep the shared edge seamless.
    float shoulder = max(outsideCircle, max(x - 1.0, max(y, -radius - y)));
    return min(body, shoulder);
}
