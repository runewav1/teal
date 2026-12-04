// Premultiplied panel material. The clip and backdrop use the same shape.
cbuffer Panel : register(b0)
{
    float4 rect;
    float4 radii;
    float2 positionScale;
    float borderWidth;
    float padding;
    float4 fill;
    float4 border;
    float2 shoulders;
};

float4 main(PSInput input) : SV_Target
{
    float distance = shell_mask_distance(input, radii, shoulders);
    float coverage = saturate(0.5 - distance);
    if (borderWidth <= 0.0)
        return fill * coverage;

    float inner = saturate(0.5 - distance - borderWidth);
    float4 edge = border + fill * (1.0 - border.a);
    return fill * inner + edge * (coverage - inner);
}
