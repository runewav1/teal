// Teal cursor trail pixel shader.
//
// Kitty's `trail.slang`: the trail is masked inside the current cursor
// rectangle so the live cursor stays crisp, and the output is premultiplied.

cbuffer Trail : register(b0)
{
    float4 corners01;
    float4 corners23;
    float4 cursorRect;   // left, top, right, bottom in pixels
    float4 color;        // premultiplied rgb * opacity, opacity
    float2 positionScale;
    float2 padding;
};

float4 main(float4 position : SV_Position) : SV_Target
{
    float inX = step(cursorRect.x, position.x) * step(position.x, cursorRect.z);
    float inY = step(cursorRect.y, position.y) * step(position.y, cursorRect.w);
    return color * (1.0 - inX * inY);
}
