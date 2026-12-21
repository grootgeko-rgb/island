// Text-layer composite (3.4b): the cached D2D text/trail layer over the
// liquid backdrop as one fullscreen triangle with no vertex buffer. The
// layer is premultiplied, so the blend state (ONE, INV_SRC_ALPHA) does the
// compositing; this shader only samples it 1:1.

Texture2D layer : register(t0);
SamplerState linear_clamp : register(s0);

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

float4 PSMain(VSOut i) : SV_Target
{
    return layer.Sample(linear_clamp, i.uv);
}
