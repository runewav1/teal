// Filter premultiplied color and alpha together, then replace the original
// backdrop only within the effect mask.
cbuffer Composite : register(b0)
{
    float4 rect;
    float4 radii;
    float2 positionScale;
    float strength;
    float inverseBlurScale;
    float hasLayer;
    float opacity;
    float2 blurLastCenter;
    float4 layerDim;
    float4 windowClear;
    float4 border;
    float4 widths; // left, top, right, bottom
};

Texture2D<float4> below : register(t0);
Texture2D<float4> layer : register(t1);
Texture2D<float4> filtered : register(t2);
SamplerState linearClamp : register(s0);

float4 main(PSInput input) : SV_Target
{
    int2 pixel = int2(input.position.xy);
    float edge = rounded_mask_distance(input, radii);
    float coverage = saturate(0.5 - edge);
    float4 content = 0.0;
    if (hasLayer > 0.0)
    {
        content = layer.Load(int3(pixel, 0));
        // Match the direct tile overlay, including its contribution to alpha.
        if (hasLayer == 2.0)
            content = content * (1.0 - layerDim.a) + layerDim;
        else
            content.rgb = content.rgb * (1.0 - layerDim.a) + layerDim.rgb * content.a;
        if (border.w > 0.0)
        {
            PSInput inner = input;
            inner.local -= widths.xy;
            inner.size -= widths.xy + widths.zw;
            float4 inset = min(widths.xzzx, widths.yyww);
            float stroke = any(inner.size <= 0.0) ? 1.0 :
                saturate(rounded_mask_distance(inner, max(radii - inset, 0.0)) + 0.5);
            content = lerp(content, float4(border.rgb, 1.0), stroke);
        }
        if (hasLayer == 2.0)
        {
            float4 base = windowClear;
            if (opacity < 1.0)
                base = below.Load(int3(pixel, 0));
            return lerp(base, content, coverage * opacity);
        }
        content *= opacity;
        // The layer-only pipeline uses fixed-function premultiplied blending.
        if (strength == 0.0)
            return content * coverage;
    }
    float4 original = 0.0;
    if (coverage < 1.0 || strength < 1.0)
        original = below.Load(int3(pixel, 0));
    float4 background = original;
    if (strength > 0.0)
    {
        uint width, height;
        filtered.GetDimensions(width, height);
        float2 center = clamp(input.position.xy * inverseBlurScale, 0.5, blurLastCenter);
        background = lerp(original, filtered.SampleLevel(linearClamp, center / float2(width, height), 0), strength);
    }
    background = content + background * (1.0 - content.a);
    return lerp(original, background, coverage);
}
