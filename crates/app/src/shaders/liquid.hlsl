// Liquid displacement backdrop (3.4): a fullscreen triangle with no vertex
// buffer, two octaves of domain warp around a bass ripple, and a four-stop
// palette gradient with a specular peak and a darkened centre so the lyric
// text keeps its contrast.

cbuffer Params : register(b0)
{
    float4 stop0;
    float4 stop1;
    float4 stop2;
    float4 stop3;
    float4 motion; // x drift (rad), y ripple phase, z bass amp, w aspect
    float4 flags;  // x reduced motion, y centre darkening, z seconds, w unused
};

struct VSOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut VSMain(uint id : SV_VertexID)
{
    VSOut o;
    float2 p = float2((id << 1) & 2, id & 2); // (0,0) (2,0) (0,2)
    o.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.uv = p; // 0..1 across the screen after interpolation
    return o;
}

// Two octaves: a slow swell, then a finer fold of the already-warped point.
float2 flow_warp(float2 p, float t)
{
    float2 a = float2(sin(p.y * 3.1 + t * 0.7), cos(p.x * 2.7 - t * 0.6));
    float2 b = float2(cos((p.x + a.x) * 5.3 - t * 0.45), sin((p.y + a.y) * 4.9 + t * 0.38));
    return a * 0.025 + b * 0.012;
}

// A ring travelling out from the centre and fading as it goes: the onset.
float2 radial_bass_surge(float2 p, float phase, float amp)
{
    float d = length(p) + 1e-4;
    float ring = d - phase * 1.15;
    float s = amp * exp(-28.0 * ring * ring) * (1.0 - phase);
    return p / d * s * 0.05;
}

float3 gradient(float n)
{
    float x = saturate(n) * 3.0;
    float3 c = lerp(stop0.rgb, stop1.rgb, saturate(x));
    c = lerp(c, stop2.rgb, saturate(x - 1.0));
    return lerp(c, stop3.rgb, saturate(x - 2.0));
}

float4 PSMain(VSOut i) : SV_Target
{
    bool reduced = flags.x > 0.5;
    float t = reduced ? 0.0 : motion.x;
    float2 q = (i.uv - 0.5) * float2(motion.w, 1.0);
    float2 uv_warped = reduced
        ? q
        : q + flow_warp(q, t) + radial_bass_surge(q, motion.y, motion.z);
    float n = 0.48
        + 0.25 * sin(3.0 * uv_warped.x + t) * cos(4.0 * uv_warped.y - t)
        + 0.21 * cos(2.0 * uv_warped.x + 4.0 * uv_warped.y + t)
        + 0.08 * sin(5.0 * uv_warped.x - 3.0 * uv_warped.y - t);
    float d = length(q);
    float behind = exp(-d * d * 26.0);                  // the active word's spot
    float edge = lerp(1.0, 0.55, smoothstep(0.35, 1.0, d));
    float vig = edge * (1.0 - 0.55 * behind * flags.y); // darker behind text
    float spec = pow(saturate(n), 6.0) * 0.16;          // subtle highlight
    float3 col = gradient(n) * vig + spec;
    col *= lerp(1.0, 0.6, flags.x);                     // reduced: static, dark
    return float4(col, 1.0);
}
