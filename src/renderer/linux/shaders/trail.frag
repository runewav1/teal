#version 450

// Teal Linux cursor trail pixel shader.
//
// Kitty's `trail.slang`: the trail is masked inside the current cursor
// rectangle so the live cursor stays crisp. The color arrives premultiplied
// and blends with ONE / INV_SRC_ALPHA.

layout(push_constant) uniform Push {
    vec4 corners01;
    vec4 corners23;
    vec4 cursorRect;   // left, top, right, bottom in pixels
    vec4 color;        // premultiplied rgb * opacity, opacity
    vec2 positionScale;
    vec2 padding;
    uint srgbTarget;
    uint pad;
} pc;

layout(location = 0) out vec4 outColor;

vec3 srgb_to_linear(vec3 c) {
    vec3 low = c / 12.92;
    vec3 high = pow((c + 0.055) / 1.055, vec3(2.4));
    vec3 low_mask = vec3(1.0) - step(vec3(0.04045), c);
    return mix(high, low, low_mask);
}

vec3 linear_to_srgb(vec3 c) {
    vec3 low = c * 12.92;
    vec3 high = 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055;
    vec3 low_mask = vec3(1.0) - step(vec3(0.0031308), c);
    return mix(high, low, low_mask);
}

void main() {
    float inX = step(pc.cursorRect.x, gl_FragCoord.x) * step(gl_FragCoord.x, pc.cursorRect.z);
    float inY = step(pc.cursorRect.y, gl_FragCoord.y) * step(gl_FragCoord.y, pc.cursorRect.w);
    vec3 rgb = srgb_to_linear(pc.color.rgb);
    if (pc.srgbTarget == 0u) {
        rgb = linear_to_srgb(max(rgb, vec3(0.0)));
    }
    outColor = vec4(rgb, pc.color.a) * (1.0 - inX * inY);
}
