// Liquid displacement backdrop (3.4): a fullscreen triangle with no vertex
// buffer, two octaves of domain warp around a bass ripple, and a four-stop
// palette gradient with a specular peak and a darkened centre so the lyric
// text keeps its contrast.
//
// Every named theme is its own pixel-shader entry point (PSRiso ... PSAurora)
// over these shared helpers. The old single PSMain dispatched on flags.w, which
// made one shader carry the register pressure of all twelve looks; with one
// entry per theme the compiler only sees the code a theme actually runs.

cbuffer Params : register(b0)
{
    float4 stop0;
    float4 stop1;
    float4 stop2;
    float4 stop3;
    float4 motion; // x drift (rad), y ripple phase, z bass amp, w aspect
    // x reduced motion, z cover art present. y is unused (it used to be centre
    // darkening) and w carries the theme index for the Rust-side entry-point
    // dispatch: both stay in the layout so the Rust buffer keeps this packing.
    float4 flags;
    float4 pools[6]; // xy centre, z radius, w audio envelope
    float4 bands; // legacy 3-band view: bass, mid, treble and impulse
    float4 wave; // legacy: time, phase, dominant band and orientation
    // Six-band analysis, low to high: Kick, Bass, Guitar, Vocal, Violin,
    // Hats. Band i lives at [i/4][i%4]; the second register's z and w are
    // unused for every array below.
    float4 levels[2]; // band envelopes
    float4 onsets[2]; // onset flash per band
    float4 echoLife[2]; // echo life per band, 0..1
    float4 echoAmp[2]; // echo amplitude per band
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
    return p / d * s * 0.092;
}

float3 gradient(float n)
{
    float x = saturate(n) * 3.0;
    float3 c = lerp(stop0.rgb, stop1.rgb, saturate(x));
    c = lerp(c, stop2.rgb, saturate(x - 1.0));
    return lerp(c, stop3.rgb, saturate(x - 2.0));
}

// Advect the colour field with a broad current, then displace each
// meniscus locally. The falling envelope sends a crest out from each hit.
float3 tide(float2 q, float t)
{
    float2 p = q;
    p.x += 0.064*sin(9*q.y+t);
    p.y += 0.065*sin(7*p.x-t)+0.022*cos(17*p.x+2*t);
    p += 0.018*float2(cos(16*p.y+6*p.x-2*t),sin(12*p.x-9*p.y+t));
    float3 pigment = 0;
    float density = 0;
    float glint = 0;
    [unroll] for(int j=0;j<6;++j)
    {
        float4 pool = pools[j];
        float2 delta = p-pool.xy;
        float radius = length(delta)/max(0.001,pool.z);
        float a = pool.w;
        float wave = radius - (1.0-a)*1.65;
        float crest = a*exp(-10*wave*wave);
        float d = radius - 0.20*crest - 0.13*a*sin(23*(p.x+p.y)+6*a+j);
        float w = (1.0+0.45*a)/(1.0+2*d*d*d*d);
        float3 dye = j%3==0 ? stop1.rgb : (j%3==1 ? stop2.rgb : stop3.rgb);
        pigment += dye*w;
        density += w;
        glint += crest*exp(-48*wave*wave);
    }
    float rim = smoothstep(0.06,0.44,abs(q.y));
    float edge = density-0.49;
    float gloss = 0.19*exp(-480*edge*edge)+0.25*glint;
    float3 ink = pigment/max(0.001,density);
    float wash = 0.5*saturate(1.45*density)+0.5*smoothstep(0.26,0.59,density);
    return lerp(stop0.rgb,ink,wash*(0.22+0.78*rim))+gloss*rim;
}

// Broad low-frequency lobes, narrower mid folds and fine high-frequency ripples.
float shape(float theta) {
    return bands.w*sin((3.0+3.0*wave.z)*theta + wave.w - wave.y);
}

// Speaker-liquid height field and studio lighting.
float liquid_height(float2 p) {
    float2 warp = float2(
        sin(p.y * 2.4 + wave.x * 0.45),
        cos(p.x * 2.4 - wave.x * 0.38)
    ) * (0.025 + 0.035 * bands.x);
    float2 q = p + warp;

    float r = length(q);
    float theta = atan2(q.y, q.x + 1e-5);
    float center_mask = smoothstep(0.0, 0.14, r);
    float speaker_env = exp(-r * r * 0.85);
    float field_env = exp(-r * 0.38);

    float dome = exp(-r * r * 2.8) * (0.10 + 0.38 * bands.x + 0.32 * bands.w);
    float wave_radial = cos(r * 9.5 - wave.y * 2.8) * exp(-r * 0.75) * (0.10 + 0.35 * bands.x);

    float shock_r = (1.0 - bands.w) * 1.45;
    float shock_diff = (r - shock_r + 0.12*shape(theta)) * 5.5;
    float shock_ring = exp(-shock_diff * shock_diff) * bands.w * 0.40 * smoothstep(0.0, 0.18, r);

    float radial_stand = cos(r * 15.0) * cos(wave.y * 1.8)
                       * (0.55 + 0.45 * cos((4.0+2.0*wave.z) * theta + wave.w*bands.w + wave.x * 0.25) * center_mask);
    float star_stand = sin(r * 22.0 - 0.5) * sin(wave.x * 4.0 + wave.y)
                     * cos(10.0 * theta - wave.x * 0.3) * center_mask;

    float k_hex = 11.5;
    float hex = (
        cos(q.x * k_hex) +
        cos((-0.5 * q.x + 0.8660254 * q.y) * k_hex) +
        cos((-0.5 * q.x - 0.8660254 * q.y) * k_hex)
    ) / 3.0;
    float hex_osc = hex * cos(wave.x * 3.1 + wave.y * 1.2);
    float faraday_beads = pow(max(0.0, 0.5 + 0.5 * hex_osc), 2.4) * 1.6 - 0.4;

    float faraday = (
        radial_stand * (0.08 + 0.22 * bands.x) +
        star_stand * (0.04 + 0.16 * bands.y) +
        faraday_beads * (0.06 + 0.28 * bands.y)
    ) * (0.35 + 0.65 * speaker_env) * field_env;

    float cap_rings = sin(r * 34.0 - wave.x * 9.0) * 0.5
                    + cos(q.x * 26.0 + q.y * 18.0 + wave.x * 7.0) * 0.25
                    + cos(q.x * 18.0 - q.y * 26.0 - wave.x * 6.5) * 0.25;
    float capillary = cap_rings * (0.012 + 0.055 * bands.z) * field_env;

    return dome + wave_radial + shock_ring + faraday + capillary;
}

float3 speaker(float2 p) {
    float eps = 0.0025;
    float h0 = liquid_height(p);
    float hx = liquid_height(p + float2(eps, 0.0));
    float hy = liquid_height(p + float2(0.0, eps));

    float bump = 0.42;
    float3 normal = normalize(float3(-(hx - h0) * bump, -(hy - h0) * bump, eps));

    float3 V = normalize(float3(-p * 0.25, 1.0));
    float ndotv = max(dot(normal, V), 0.0);
    float fresnel = pow(max(1.0 - ndotv, 0.0), 3.2);

    float l1_ang = wave.x * 0.35;
    float l2_ang = -wave.x * 0.27 + 2.2;
    float3 L1 = normalize(float3(cos(l1_ang) * 0.85, sin(l1_ang) * 0.85, 0.55));
    float3 L2 = normalize(float3(cos(l2_ang) * 0.85, sin(l2_ang) * 0.85, 0.50));

    float3 H1 = normalize(L1 + V);
    float3 H2 = normalize(L2 + V);

    float spec1 = pow(max(dot(normal, H1), 0.0), 42.0) * (0.75 + 0.65 * bands.x);
    float spec2 = pow(max(dot(normal, H2), 0.0), 36.0) * (0.65 + 0.60 * bands.y);
    float diff1 = pow(max(dot(normal, L1), 0.0), 3.0);
    float diff2 = pow(max(dot(normal, L2), 0.0), 3.0);

    float crest = smoothstep(0.02, 0.55, h0);
    float3 irid = 0.5 + 0.5 * cos(float3(0.0, 2.1, 4.2) + h0 * 5.0 + fresnel * 4.0 + wave.x * 0.4);
    float3 tint_a = lerp(stop1.rgb, irid, 0.18);
    float3 tint_b = lerp(stop2.rgb, irid, 0.18);

    float3 col = float3(0.012, 0.014, 0.022);
    col += tint_a * (diff1 * 0.14 + fresnel * (0.35 + 0.25 * bands.x) * (1.0 - crest * 0.5));
    col += tint_b * (diff2 * 0.14 + fresnel * (0.35 + 0.25 * bands.y) * crest);
    col += tint_a * spec1 * 0.95 + tint_b * spec2 * 0.85;
    col += 1.0 * (spec1 * spec1 * 0.25 + spec2 * spec2 * 0.18);

    float vig = (1.0-smoothstep(0.45, 2.35, length(p))) * 0.65 + 0.35;
    col *= vig;

    col = (col * (2.51 * col + 0.03)) / (col * (2.43 * col + 0.59) + 0.14);
    col = clamp(col, 0.0, 0.88);

    return col;
}

// Smoke Ring instrument tints: rose punch, cocoa, caramel, dusty rose,
// tan-brown and shady-white wisps.
static const float3 COL_KICK   = float3(0.88, 0.32, 0.56);
static const float3 COL_BASS   = float3(0.56, 0.35, 0.27);
static const float3 COL_GUITAR = float3(0.76, 0.55, 0.40);
static const float3 COL_VOCAL  = float3(0.82, 0.48, 0.64);
static const float3 COL_VIOLIN = float3(0.78, 0.64, 0.54);
static const float3 COL_HATS   = float3(0.75, 0.72, 0.70);

// Smoke Ring: a six-band vortex of layered smoke. Ring levels breathe the
// core, onsets kick the folds, and the two lowest bands leave wake rings.
float3 smokeRing(float2 p) {
    float t  = wave.x;
    float ph = wave.y;

    float kick   = saturate(levels[0].x);
    float bass   = saturate(levels[0].y);
    float guitar = saturate(levels[0].z);
    float vocal  = saturate(levels[0].w);
    float violin = saturate(levels[1].x);
    float hats   = saturate(levels[1].y);

    float kHit = saturate(onsets[0].x);
    float bHit = saturate(onsets[0].y);
    float gHit = saturate(onsets[0].z);
    float vHit = saturate(onsets[0].w);
    float hit  = saturate(max(bands.w, max(kHit, bHit)));

    // 1. 2D fluid advection before the polar conversion.
    float2 q = p;
    q += float2(
        sin(p.y * 4.4 + ph * 0.55 + t * 0.28),
        cos(p.x * 4.1 - ph * 0.50 - t * 0.24)
    ) * (0.022 + 0.032 * bass + 0.024 * guitar + 0.018 * kHit);

    q += float2(
        cos((p.x + p.y) * 7.8 - ph * 0.95),
        sin((p.x - p.y) * 7.6 + ph * 0.90)
    ) * (0.010 + 0.020 * guitar + 0.016 * vocal + 0.014 * gHit);

    q += float2(
        sin(p.y * 16.0 - ph * 1.8 + t * 1.4),
        cos(p.x * 16.0 + ph * 1.7 - t * 1.3)
    ) * (0.002 + 0.008 * violin + 0.006 * hats);

    float r = length(q);
    float theta = atan2(q.y, q.x + 1e-5);
    float centerMask = smoothstep(0.0, 0.10, r);

    // 2. Macro ring breathing and integer vortex lobes.
    float rRing = 0.275 + 0.056 * kick + 0.042 * kHit + 0.024 * bass;
    float lobe3 = sin(3.0 * theta + ph * 0.65 + t * 0.18);
    float lobe5 = cos(5.0 * theta - ph * 0.90 - t * 0.22);
    float lobe7 = sin(7.0 * theta + ph * 1.25);
    float flex = (0.018 + 0.028 * kHit + 0.020 * bass) * lobe3
               + (0.010 + 0.024 * guitar + 0.018 * gHit) * lobe5
               + (0.005 + 0.014 * violin) * lobe7;
    float dBase = r - (rRing + flex * centerMask);

    // 3. Poloidal smoke curl and billowing turbulence.
    float spin = 0.20 * t + 0.78 * ph;
    float curl = theta + (2.5 + 0.45 * bass + 0.40 * guitar) * r - spin;

    float swirlAmp = 1.0 + 0.65 * guitar + 0.55 * vocal + 0.55 * hit + 0.35 * kick;
    float fold = (0.024 * sin(3.0 * curl + 0.45 * ph + 0.35 * t)
                + 0.015 * cos(5.0 * curl - 0.65 * ph - 0.28 * t)
                + 0.008 * sin(8.0 * curl + 0.95 * ph)) * swirlAmp;

    float d = dBase - fold;

    // Multi-octave smoke texture.
    float fiber1 = sin(7.0 * curl - 22.0 * d + 1.1 * ph + 0.3 * t);
    float fiber2 = cos(11.0 * curl - 42.0 * d - 1.35 * ph);
    float fiber3 = sin(17.0 * curl - 68.0 * d + 2.1 * ph + 1.5 * t);
    float fiber = fiber1 + 0.55 * fiber2;

    d += (0.014 + 0.016 * guitar + 0.012 * vocal + 0.010 * bass) * fiber
       + (0.004 + 0.013 * hats + 0.008 * violin) * fiber3;

    // 4. Volumetric smoke layers.
    float puff = saturate(0.55 * kick + 0.55 * bass + 0.45 * hit + 0.35 * vocal);

    float cloudPatch = 0.52 + 0.32 * fiber1 + 0.16 * fiber2;
    float cloudMask = smoothstep(0.05, 0.95, cloudPatch);

    float kPlume = lerp(34.0, 17.0, puff);
    float plume = exp(-kPlume * d * d) * (0.45 + 0.55 * cloudMask);

    float kBody = lerp(95.0, 44.0, puff);
    float body = exp(-kBody * d * d) * (0.38 + 0.62 * cloudMask);

    float streak = 0.5 + 0.5 * cos(58.0 * d + 1.6 * fiber + 3.0 * curl);
    float ridge = exp(-lerp(220.0, 110.0, saturate(kHit + vocal)) * d * d) * (0.35 + 0.65 * streak);

    // Two wake rings: only Kick and Bass echoes drive the wake.
    float wake = 0.0;
    [unroll] for (int k = 0; k < 2; k++) {
        float life = k == 0 ? echoLife[0].x : echoLife[0].y;
        float amp  = k == 0 ? echoAmp[0].x : echoAmp[0].y;
        float rw = rRing + life * (k == 0 ? 0.24 : 0.18);
        float dw = r - rw - 0.65 * fold - 0.015 * fiber;
        float tw = 0.024 + 0.048 * life;
        float env = amp * smoothstep(0.0, 0.10, life) * pow(saturate(1.0 - life), 1.45);
        wake += exp(-(dw * dw) / (tw * tw)) * env * (0.45 + 0.55 * cloudMask);
    }

    float coreBed = exp(-2.9 * r * r) * (0.06 + 0.16 * kick + 0.12 * bass + 0.10 * vocal) * (0.65 + 0.35 * cloudMask);

    // 5. Base Smoke Ring gradient (dark base -> pink -> light brown -> white).
    float smokeIntensity = saturate(coreBed + plume * 0.36 + body * (0.46 + 0.26 * vocal + 0.22 * bass) + wake * 0.55 + ridge * (0.30 + 0.28 * kHit));
    float3 col = gradient(smokeIntensity);

    // 6. Directional light scatter inside the smoke.
    float light = 0.48 + 0.32 * sin(3.0 * curl + 0.65 * ph) + 0.20 * cos(5.0 * curl - 0.4 * ph + t * 0.3);
    float sideA = 0.5 + 0.5 * sin(2.0 * theta + ph * 0.45);
    float sideB = 0.5 + 0.5 * cos(3.0 * theta - ph * 0.55 + 1.2);
    float outerEdge = smoothstep(-0.02, 0.16, dBase);

    col += COL_KICK   * (body * 0.40 + wake * 0.60) * light * (0.22 + 0.80 * kick + 0.65 * kHit);
    col += COL_BASS   * (plume * 0.52 + wake * 0.38) * (0.20 + 0.85 * bass + 0.50 * bHit) * (0.55 + 0.45 * sideA);
    col += COL_GUITAR * body * streak * (0.14 + 0.78 * guitar + 0.45 * gHit) * sideB;
    col += COL_VOCAL  * (body * 0.40 + ridge * 0.50) * light * (0.10 + 0.65 * vocal + 0.40 * vHit);
    col += COL_VIOLIN * (ridge * 0.58 + plume * 0.42 * outerEdge) * streak * (0.10 + 0.85 * violin) * (0.45 + 0.55 * (1.0 - sideA));
    col += COL_HATS   * (ridge * 0.52 + body * 0.32 * outerEdge) * (0.3 + 0.7 * saturate(fiber3)) * (0.06 + 0.68 * hats);

    return col;
}

// ---------------------------------------------------------------------------
// preview themes (5..11).
//
// The preview runs in a y-up space; PSMain flips q for these before calling
// them because SV_Position/uv are top-down in D3D11. Uniforms map strictly:
// u_time -> wave.x, u_phase -> wave.y, u_impulse -> bands.w,
// u_aspect -> motion.w, u_ringLevel/Onset/EchoLife/EchoAmp -> the two-register
// arrays, u_stopN -> stopN. u_res and u_scale are not needed: the ASCII grid
// is computed in normalized q space, so glyphs are the same size at any DPI.
// ---------------------------------------------------------------------------

// The preview's ASCII sky tint (`ASCII_PALETTES[0].sky`): a shader constant,
// like the Smoke Ring instrument tints, because it is not one of the stops.
static const float3 ASCII_SKY = float3(89.0, 145.0, 199.0) / 255.0;

float hash12(float2 p)
{
    float3 p3 = frac(p.xyx * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.x + p3.y) * p3.z);
}

float2 hash22(float2 p)
{
    float3 p3 = frac(p.xyx * float3(0.1031, 0.1030, 0.0973));
    p3 += dot(p3, p3.yzx + 33.33);
    return frac((p3.xx + p3.yz) * p3.zy);
}

float vnoise(float2 p)
{
    float2 i = floor(p);
    float2 f = frac(p);
    float2 u = f * f * (3.0 - 2.0 * f);
    return lerp(
        lerp(hash12(i), hash12(i + float2(1.0, 0.0)), u.x),
        lerp(hash12(i + float2(0.0, 1.0)), hash12(i + float2(1.0, 1.0)), u.x),
        u.y
    );
}

float fbm(float2 p)
{
    float v = 0.0;
    float a = 0.5;
    [unroll] for (int i = 0; i < 4; i++)
    {
        v += a * vnoise(p);
        // GLSL mat2(0.80, -0.60, 0.60, 0.80) is column-major: the product is
        // (0.8x + 0.6y, -0.6x + 0.8y).
        p = float2(0.80 * p.x + 0.60 * p.y, -0.60 * p.x + 0.80 * p.y) * 2.03
            + float2(11.3, 7.1);
        a *= 0.5;
    }
    return v;
}

// Explicit scalar rotation instead of a GLSL mat2: HLSL mul() is row/column
// sensitive, and this is the preview's intended counter-clockwise turn.
float2 rot2(float2 p, float a)
{
    float s = sin(a);
    float c = cos(a);
    return float2(c * p.x - s * p.y, s * p.x + c * p.y);
}

/* ---------------- THEME 7: CHROMATIC ASCII · VELVET HORIZON --------------- */
float3 horizonPalette(float v, float hueMix, float shift)
{
    float x = saturate(v) * 3.0;
    float3 midA = lerp(stop1.rgb, ASCII_SKY, 0.25 + 0.35 * (0.5 + 0.5 * sin(shift)) + 0.22 * hueMix);
    float3 midB = lerp(stop2.rgb, ASCII_SKY, 0.18 + 0.42 * hueMix);
    float3 top  = lerp(stop3.rgb, stop2.rgb, 0.25 * (1.0 - hueMix));

    float3 col = lerp(stop0.rgb, midA, saturate(x));
    col = lerp(col, midB, saturate(x - 1.0));
    return lerp(col, top, saturate(x - 2.0));
}

// 5x6 procedural ASCII masks: ' ', '.', ':', '-', '~', '+', 'x', '*', '#', '@'
bool asciiGlyph(int idx, int gx, int gy)
{
    int mask = 0;
    if      (idx == 1) mask = 128;        // .
    else if (idx == 2) mask = 4194432;    // :
    else if (idx == 3) mask = 458752;     // -
    else if (idx == 4) mask = 10158080;   // ~
    else if (idx == 5) mask = 4657152;    // +
    else if (idx == 6) mask = 18157905;   // x
    else if (idx == 7) mask = 156718208;  // *
    else if (idx == 8) mask = 368409920;  // #
    else if (idx >= 9) mask = 488363534;  // @
    int bit = (5 - gy) * 5 + (4 - gx);
    return ((mask >> bit) & 1) != 0;
}

float3 themeAscii(float2 q, float t)
{
    float bass   = saturate(levels[0].x * 0.55 + levels[0].y * 0.70);
    float warm   = saturate(levels[0].z * 0.55 + levels[0].w * 0.75);
    float shine  = saturate(levels[1].x * 0.65 + levels[1].y * 0.55);
    float kickW  = saturate(echoLife[0].x * echoAmp[0].x);
    float bassW  = saturate(echoLife[0].y * echoAmp[0].y);
    float vocW   = saturate(echoLife[0].w * echoAmp[0].w);
    float hatW   = saturate(max(onsets[1].y, echoLife[1].y * echoAmp[1].y * 0.85));
    float ph     = wave.y * 0.52;

    // Normalized grid: 45 cells across the height, a 12x16 glyph inside each.
    float2 cellSizeQ = float2(0.75 / 45.0, 1.0 / 45.0);
    float2 g     = q / cellSizeQ;
    float2 cell  = floor(g);
    float2 cq    = (cell + 0.5) * cellSizeQ;

    // 1. Two-stage fluid silk warp
    float2 w1 = float2(
        sin(cq.y * 2.4 + ph * 0.52 + t * 0.14),
        cos(cq.x * 2.2 - ph * 0.45 - t * 0.12)
    ) * (0.14 + 0.08 * bass + 0.06 * warm);
    float2 p = cq + w1;
    float2 w2 = float2(
        cos(p.x * 3.5 - p.y * 2.7 + ph * 0.36 + t * 0.10),
        sin(p.y * 3.3 + p.x * 2.6 - ph * 0.32 - t * 0.09)
    ) * (0.08 + 0.06 * warm);
    p += w2;

    float waveA = 0.5 + 0.5 * sin(p.x * 2.7 + p.y * 3.8 - ph * 0.60 - t * 0.16);
    float waveB = 0.5 + 0.5 * cos(p.x * 4.3 - p.y * 3.0 + ph * 0.46 + t * 0.14);
    float silk  = pow(waveA * 0.60 + waveB * 0.40, 1.32);

    // 2. Expanding beat and vocal echo shockwave rings through the matrix
    float2 cLeft  = float2(-0.34 * min(1.4, motion.w), 0.12 * sin(ph * 0.35));
    float2 cRight = float2( 0.34 * min(1.4, motion.w), -0.12 * cos(ph * 0.30));
    float rKick = (1.0 - echoLife[0].x) * 0.95;
    float rBass = (1.0 - echoLife[0].y) * 0.85;
    float ring1 = exp(-pow((length(cq - cLeft)  - rKick) * 9.5, 2.0)) * kickW;
    float ring2 = exp(-pow((length(cq - cRight) - rBass) * 9.0, 2.0)) * bassW;
    float acousticRipple = saturate(ring1 + ring2);

    // 3. Drifting vertical and diagonal harmonic cascades (silk rain trails)
    float colSeed = hash12(float2(cell.x, 3.7));
    float cascade = frac(cell.y * 0.055 + t * (0.42 + 0.25 * colSeed) + ph * 0.28 + colSeed * 6.0);
    float trail = pow(1.0 - cascade, 5.2) * (0.28 + 0.48 * warm + 0.35 * vocW);

    // 4. Sweeping horizon aura glow
    float horizonWave = exp(-abs(cq.y - 0.14 * sin(cq.x * 2.1 + ph * 0.35)) * 4.2) * (0.25 + 0.28 * warm);

    // 5. Peripheral character sparkles reacting to hats and violin
    float cellRand = hash12(cell + float2(11.3, 5.9));
    float sparkCycle = 0.5 + 0.5 * sin(t * (3.0 + cellRand * 5.0) + ph * 1.4 + cellRand * 37.0);
    float sparkle = step(0.86, cellRand) * pow(sparkCycle, 3.0) * (0.25 + 0.75 * hatW + 0.40 * shine);

    float lum = saturate(0.10 + silk * (0.52 + 0.22 * warm + 0.15 * shine)
                         + horizonWave * 0.45 + acousticRipple * 0.65 + trail * 0.52 + sparkle * 0.55);
    float cMix = saturate(0.5 + 0.5 * sin(p.x * 1.9 - p.y * 2.2 + t * 0.12 + ph * 0.28)
                          + 0.25 * shine + 0.25 * acousticRipple);

    // Dynamic glyph morphing between neighbouring character shapes on beats
    float shimmerPhase = sin(t * 7.5 + cellRand * 24.0 + ph * 1.6);
    float glyphDrive = saturate(lum * (0.94 + 0.18 * levels[0].w) + 0.08 * shimmerPhase * (shine + hatW));
    int idx = (int)clamp(floor(glyphDrive * 9.99), 0.0, 9.0);
    if (sparkle > 0.42) idx = max(idx, (shimmerPhase > 0.0) ? 7 : 6); // '*' or 'x'

    // Sub-cell breathing jitter (keeps characters intact inside padding)
    float2 local = frac(g) * float2(12.0, 16.0);
    float2 subNudge = float2(sin(t * 2.8 + cell.y * 0.6 + ph), cos(t * 2.4 + cell.x * 0.5 - ph))
                    * (0.35 * acousticRipple + 0.20 * shine);
    float2 sl = local + subNudge;
    int gx = (int)floor((sl.x - 1.0) * 0.5);
    int gy = 5 - (int)floor((sl.y - 2.0) * 0.5);
    bool on = (sl.x >= 1.0 && sl.x < 11.0 && sl.y >= 2.0 && sl.y < 14.0
               && gx >= 0 && gx < 5 && gy >= 0 && gy < 6)
               && asciiGlyph(idx, gx, gy);

    // Soft radial per-cell glow halo around active characters
    float2 cellCentered = local * float2(1.0 / 12.0, 1.0 / 16.0) - 0.5;
    float halo = exp(-dot(cellCentered, cellCentered) * 7.5) * (0.18 + 0.42 * lum + 0.35 * acousticRipple);

    float3 ink = horizonPalette(saturate(lum * 1.08 + 0.05), cMix, t * 0.14);
    float3 bed = lerp(stop0.rgb, ink, 0.12 + 0.16 * lum + 0.14 * halo);
    float glyphAlpha = on ? (0.48 + 0.52 * saturate(lum + sparkle * 0.4)) : 0.0;
    return lerp(bed, ink * (1.16 + 0.25 * acousticRipple + 0.22 * sparkle), glyphAlpha);
}

/* ---------------- THEME 8: PRISMATIC SILK --------------------------------- */
float silkFoldHeight(float2 p, float t, float ph, float energy, float hit)
{
    float2 w = float2(
        sin(p.y * 2.6 - p.x * 1.4 + ph * 0.35 + t * 0.14),
        cos(p.x * 2.3 + p.y * 1.5 - ph * 0.30 - t * 0.12)
    ) * (0.28 + 0.12 * energy);
    float2 q = p + w;

    float diag   = q.x * 1.35 + q.y * 0.95;
    float crossD = q.x * 0.65 - q.y * 1.25;

    float f1 = sin(diag * 4.8 + sin(crossD * 2.4 + ph * 0.45) * 1.35 - ph * 0.55);
    float f2 = cos(diag * 8.5 - crossD * 2.0 + ph * 0.70 + t * 0.18) * 0.42;
    float f3 = sin(diag * 15.0 + crossD * 4.5 - ph * 1.4) * (0.03 + 0.11 * hit + 0.06 * energy);

    float h = 0.5 + 0.5 * (f1 * 0.62 + f2 * 0.38);
    return pow(clamp(h, 0.0, 1.0), 1.45) + f3;
}

float3 themePrismaticSilk(float2 q, float t)
{
    float kick = saturate(levels[0].x * 0.72 + levels[0].y * 0.50);
    float mid  = saturate(levels[0].z * 0.52 + levels[0].w * 0.62);
    float high = saturate(levels[1].x * 0.60 + levels[1].y * 0.62);
    float hit  = saturate(max(bands.w, max(onsets[0].x, echoLife[0].x * echoAmp[0].x * 0.75)));
    float energy = saturate(kick * 0.5 + mid * 0.5);
    float ph = wave.y * 0.85;

    float eps = 0.004;
    float h0 = silkFoldHeight(q, t, ph, energy, hit);
    float hx = silkFoldHeight(q + float2(eps, 0.0), t, ph, energy, hit);
    float hy = silkFoldHeight(q + float2(0.0, eps), t, ph, energy, hit);

    float3 N = normalize(float3(-(hx - h0) * 0.62, -(hy - h0) * 0.62, eps));
    float3 V = normalize(float3(-q * 0.25, 1.0));

    float ndotv = max(dot(N, V), 0.0);
    float rim = pow(max(1.0 - ndotv, 0.0), 2.4);

    float3 L1 = normalize(float3(0.65, 0.55 + 0.16 * sin(t * 0.22), 0.52));
    float3 L2 = normalize(float3(-0.60, -0.48 + 0.16 * cos(t * 0.18), 0.48));
    float3 H1 = normalize(L1 + V);
    float3 H2 = normalize(L2 + V);

    float disp = (0.048 + 0.042 * hit + 0.028 * high) * (0.35 + 0.65 * rim);
    float3 d1 = clamp(dot(N, H1) + float3(-disp, 0.0, disp) * (N.x + N.y), 0.0, 1.0);
    float3 d2 = clamp(dot(N, H2) + float3(disp, 0.0, -disp) * (N.x - N.y), 0.0, 1.0);

    float3 spec1 = pow(d1, float3(26.0, 32.0, 40.0)) * (0.95 + 0.65 * kick + 0.55 * hit);
    float3 spec2 = pow(d2, float3(20.0, 26.0, 34.0)) * (0.72 + 0.55 * mid);

    float fringeMask = smoothstep(0.14, 0.72, rim) * (0.45 + 0.55 * max(spec1.g, spec2.g));
    float3 spectral = 0.5 + 0.5 * cos(float3(0.0, 2.05, 4.15) + rim * 6.5 + (N.x - N.y) * 2.4 + ph * 0.22);
    float3 prism = lerp(stop2.rgb, spectral, 0.68) * fringeMask;

    float3 col = stop0.rgb + stop1.rgb * (0.06 * rim);
    col += prism * (0.55 + 0.45 * energy + 0.35 * hit);
    col += lerp(stop2.rgb, spectral, 0.35) * (spec1 * 0.85 + spec2 * 0.70);
    col += lerp(stop3.rgb, float3(1.0, 0.98, 0.95), 0.5) * (pow(max(dot(N, H1), 0.0), 68.0) * (0.55 + 0.5 * hit));
    return col;
}

/* ---------------- THEME 9: CAESAR BURGUNDY SILK --------------------------- */
float satinHeight(float2 p, float t, float ph, float sway)
{
    float2 q = p + float2(
        sin(p.y * 2.4 + ph * 0.35 + t * 0.10),
        cos(p.x * 2.1 - ph * 0.30 - t * 0.09)
    ) * (0.14 + 0.08 * sway);

    float pleat1 = sin(q.x * 5.2 + q.y * 2.8 + sin(q.y * 3.1 - ph * 0.4) * 1.1 - ph * 0.45);
    float pleat2 = cos(q.x * 2.9 - q.y * 4.6 + ph * 0.32 + t * 0.11) * 0.55;
    float crease = sin(q.x * 9.8 + q.y * 6.5 - ph * 0.6) * 0.16;
    return 0.5 + 0.5 * (pleat1 * 0.62 + pleat2 * 0.38) + crease;
}

float3 themeCaesarSilk(float2 q, float t)
{
    float bass  = saturate(levels[0].x * 0.45 + levels[0].y * 0.70 + echoLife[0].y * echoAmp[0].y * 0.22);
    float warm  = saturate(levels[0].z * 0.58 + levels[0].w * 0.80 + echoLife[0].w * echoAmp[0].w * 0.28);
    float shine = saturate(levels[1].x * 0.65 + levels[1].y * 0.45 + echoLife[1].x * echoAmp[1].x * 0.32);
    float ph    = wave.y * 0.42;

    float eps = 0.0045;
    float h0 = satinHeight(q, t, ph, warm + bass);
    float hx = satinHeight(q + float2(eps, 0.0), t, ph, warm + bass);
    float hy = satinHeight(q + float2(0.0, eps), t, ph, warm + bass);

    float3 N = normalize(float3(-(hx - h0) * 0.48, -(hy - h0) * 0.48, eps));
    float3 V = normalize(float3(-q * 0.2, 1.0));
    float3 L = normalize(float3(0.45 + 0.25 * sin(t * 0.14), 0.55, 0.68));
    float3 H = normalize(L + V);

    float diff = max(dot(N, L), 0.0);
    float rim  = pow(max(1.0 - max(dot(N, V), 0.0), 0.0), 2.5);
    float spec = pow(max(dot(N, H), 0.0), 24.0);

    float3 col = lerp(stop0.rgb, stop1.rgb, smoothstep(0.18, 0.72, diff) * (0.75 + 0.35 * bass));
    col = lerp(col, stop2.rgb, smoothstep(0.55, 0.95, diff) * (0.45 + 0.45 * warm));
    float silkZone = smoothstep(0.08, 0.42, abs(q.y));
    col += stop3.rgb * (spec * (0.38 + 0.35 * shine) + rim * 0.22 * diff) * (0.35 + 0.65 * silkZone);
    return col;
}

/* ---------------- THEME 10: PAINTED SKY · STARLIGHT CLOUDS ---------------- */
float3 themePaintedClouds(float2 q, float t)
{
    float bass  = saturate(levels[0].x * 0.50 + levels[0].y * 0.70);
    float warm  = saturate(levels[0].z * 0.60 + levels[0].w * 0.80);
    float shine = saturate(levels[1].x * 0.75 + levels[1].y * 0.55);

    float kickBeat = saturate(max(onsets[0].x * 0.9, echoLife[0].x * echoAmp[0].x * 0.85) + echoLife[0].y * echoAmp[0].y * 0.45);
    float midBeat  = saturate(max(onsets[0].w * 0.9, echoLife[0].w * echoAmp[0].w * 0.80) + echoLife[0].z * echoAmp[0].z * 0.50);
    float highBeat = saturate(max(onsets[1].y, max(onsets[1].x, echoLife[1].x * echoAmp[1].x * 0.75 + echoLife[1].y * echoAmp[1].y * 0.75)));
    float ph = wave.y * 0.45;

    float3 SAGE  = float3(0xB1, 0xC4, 0xAB) / 255.0;
    float3 CREAM = stop3.rgb;
    float3 MAUVE = stop2.rgb;
    float3 PLUM  = float3(0x41, 0x25, 0x32) / 255.0;
    float3 TEAL  = stop1.rgb;
    float3 AMBER = float3(0xB3, 0x5D, 0x2B) / 255.0;

    // 1. Twilight sky vertical gradient
    float y01 = saturate(q.y + 0.5);
    float3 sky = lerp(PLUM * 0.72, TEAL * 0.92, smoothstep(0.15, 0.95, y01));
    sky = lerp(sky, AMBER * 0.55, exp(-pow((y01 - 0.14) * 3.8, 2.0)) * (0.45 + 0.35 * bass));

    // 2. Slow drifting painterly cumulus clouds framing the upper and lower sky
    float2 cp = float2(q.x * 2.2 - ph * 0.14 - t * 0.025, q.y * 3.1 + 0.06 * sin(q.x * 2.0 + ph * 0.2));
    float n = fbm(cp);
    float nEdge = fbm(cp + float2(0.12, 0.18));

    float bandWeight = smoothstep(0.08, 0.36, abs(q.y));
    float cloudBody = smoothstep(0.42 - 0.08 * warm, 0.72, n) * (0.45 + 0.55 * bandWeight);
    float sunRim = saturate((n - nEdge) * 4.5 + 0.35) * cloudBody;

    float3 cloudCol = lerp(PLUM, MAUVE, smoothstep(0.25, 0.75, n));
    cloudCol = lerp(cloudCol, CREAM, sunRim * (0.65 + 0.35 * warm));
    cloudCol = lerp(cloudCol, SAGE, smoothstep(0.65, 0.95, y01) * sunRim * 0.35);

    float3 col = lerp(sky, cloudCol, cloudBody * 0.92);

    // 3. Music-reactive stars: hero band-assigned diffraction stars
    float skyClear = smoothstep(0.62, 0.06, cloudBody);
    float skyZone  = smoothstep(0.22, 0.52, y01) * (1.0 - smoothstep(0.0, 0.16, abs(q.y)) * 0.45);
    float2 p1 = q * 13.5 + float2(t * 0.018, 0.0);
    float2 c1 = floor(p1);
    float2 f1 = frac(p1) - 0.5;
    float sr1 = hash12(c1);
    if (sr1 > 0.72 && skyZone > 0.05)
    {
        float2 jitter = (hash22(c1 + 4.1) - 0.5) * 0.36;
        float2 df = f1 - jitter;
        float bandSel = hash12(c1 + 9.3);

        float bandLevel, bandBurst;
        float3 starTint;
        if (bandSel < 0.33)
        {
            bandLevel = bass; bandBurst = kickBeat;
            starTint = lerp(CREAM, AMBER, 0.35);
        }
        else if (bandSel < 0.67)
        {
            bandLevel = warm; bandBurst = midBeat;
            starTint = lerp(CREAM, MAUVE, 0.22);
        }
        else
        {
            bandLevel = shine; bandBurst = highBeat;
            starTint = lerp(SAGE, float3(0.98, 0.97, 0.94), 0.55);
        }

        float idleTwinkle = 0.25 + 0.35 * sin(t * (1.6 + sr1 * 2.8) + sr1 * 37.0);
        float musicBlink  = 0.55 * bandLevel + 1.35 * bandBurst;
        float intensity   = saturate(idleTwinkle + musicBlink);

        float d2 = dot(df, df);
        float core = exp(-d2 * (95.0 - 40.0 * bandBurst));
        float spikes = exp(-abs(df.x) * 32.0 - abs(df.y) * 18.0)
                     + exp(-abs(df.y) * 32.0 - abs(df.x) * 18.0);
        float aura = exp(-d2 * 16.0) * 0.25 * bandBurst;
        float starShape = core + spikes * (0.28 + 0.78 * bandBurst) + aura;

        col += starTint * starShape * intensity * skyClear * skyZone * 1.15;
    }

    // Layer B: fine sparkling star dust (rapid hi-hat and melody shimmer)
    float2 p2 = q * 25.0 - float2(t * 0.012, 0.0);
    float2 c2 = floor(p2);
    float2 f2 = frac(p2) - 0.5;
    float sr2 = hash12(c2 + 19.7);
    if (sr2 > 0.80 && y01 > 0.38)
    {
        float2 j2 = (hash22(c2 + 2.3) - 0.5) * 0.38;
        float2 df2 = f2 - j2;
        float blink2 = 0.5 + 0.5 * sin(t * (3.2 + sr2 * 5.2) + sr2 * 51.0);
        float pulse2 = 0.20 + 0.85 * shine + 1.15 * highBeat + 0.45 * midBeat;
        float dust = exp(-dot(df2, df2) * 110.0) + exp(-abs(df2.x) * 36.0 - abs(df2.y) * 20.0) * 0.35 * highBeat;
        col += lerp(CREAM, SAGE, sr2) * dust * blink2 * pulse2 * skyClear * 0.90;
    }

    return col;
}

/* ---------------- THEME 11: ALBUM ART · LIQUID PRISM ---------------------- */
// The live cover: t0 is the current track's texture (or a 1x1 fallback when
// flags.z says there is none). Rows arrive top-down from the decoder while the
// preview's uv space is y-up, so v is flipped once here, in sampleArt.
Texture2D artTex : register(t0);
SamplerState artSamp : register(s0);

float3 sampleArt(float2 uv)
{
    return artTex.Sample(artSamp, float2(uv.x, 1.0 - uv.y)).rgb;
}

// A cheap blur of the cover: five bilinear taps (the centre plus the four
// diagonals at the blur radius) instead of the old nine-tap ring. The orbs
// below take a single tap, so one album-art pixel costs at most 14 texture
// fetches (5 + 5 for the two refracted layers, 4 for the quadrant orbs).
float3 sampleBlurredArt(float2 uv, float blurR)
{
    float o = blurR * 0.70710678;
    float3 acc = sampleArt(uv) * 0.20;
    acc += sampleArt(uv + float2( o,  o)) * 0.20;
    acc += sampleArt(uv + float2(-o,  o)) * 0.20;
    acc += sampleArt(uv + float2( o, -o)) * 0.20;
    acc += sampleArt(uv + float2(-o, -o)) * 0.20;
    return acc;
}

float artGlassH(float2 p, float t, float ph, float energy)
{
    float a = sin(p.x * 3.1 + p.y * 2.3 - ph * 0.60 - t * 0.16);
    float b = cos(p.x * 2.0 - p.y * 3.5 + ph * 0.45 + t * 0.12);
    float c = sin(length(p) * 4.2 - ph * 0.75) * 0.45;
    return (a * 0.50 + b * 0.35 + c * 0.30) * (1.0 + 0.30 * energy);
}

float3 themeAlbumArt(float2 q, float t)
{
    float bass = saturate(levels[0].x * 0.50 + levels[0].y * 0.70 + echoLife[0].x * echoAmp[0].x * 0.22);
    float warm = saturate(levels[0].z * 0.58 + levels[0].w * 0.78 + echoLife[0].w * echoAmp[0].w * 0.25);
    float high = saturate(levels[1].x * 0.65 + levels[1].y * 0.50 + echoLife[1].y * echoAmp[1].y * 0.28);
    float ph   = wave.y * 0.55;
    float energy = saturate(bass * 0.5 + warm * 0.5);
    bool hasArt = flags.z > 0.5;

    float2 w1 = float2(
        sin(q.y * 2.4 + ph * 0.50 + t * 0.14),
        cos(q.x * 2.2 - ph * 0.45 - t * 0.12)
    ) * (0.11 + 0.055 * bass);
    float2 w2 = float2(
        cos((q.x + q.y) * 3.6 - ph * 0.35),
        sin((q.x - q.y) * 3.4 + ph * 0.30)
    ) * (0.05 + 0.035 * warm);
    float2 flowQ = q + w1 + w2;

    float eps = 0.012;
    float h0 = artGlassH(flowQ, t, ph, energy);
    float hx = artGlassH(flowQ + float2(eps, 0.0), t, ph, energy);
    float hy = artGlassH(flowQ + float2(0.0, eps), t, ph, energy);
    float2 grad = float2(hx - h0, hy - h0) / eps;
    float3 N = normalize(float3(-grad * 0.16, 1.0));
    float3 V = normalize(float3(-q * 0.22, 1.0));
    float3 L = normalize(float3(0.55 * sin(t * 0.14 + 0.6), 0.55, 0.62));
    float3 H = normalize(L + V);

    // The two counter-rotating refracted layers.
    float2 uvA = rot2(flowQ * 0.38 + grad * 0.038, t * 0.055 + 0.12 * sin(ph * 0.25))
               + float2(0.5 + 0.07 * sin(t * 0.08), 0.5 + 0.07 * cos(t * 0.07));
    float2 uvB = rot2((q - w1 * 0.55) * 0.32 - grad * 0.028, -t * 0.042 + 1.35)
               + float2(0.5 - 0.06 * cos(t * 0.06), 0.5 + 0.06 * sin(t * 0.05));
    float3 a, b;
    if (hasArt)
    {
        a = sampleBlurredArt(uvA, 0.10);
        b = sampleBlurredArt(uvB, 0.18);
    }
    else
    {
        // No cover yet: the same fields, tinted by the theme's four stops.
        a = lerp(stop1.rgb, stop2.rgb, saturate(uvA.x + 0.5 * uvA.y));
        b = lerp(stop2.rgb, stop3.rgb, saturate(uvB.y + 0.5 * uvB.x));
    }
    float blend = 0.5 + 0.5 * sin(h0 * 2.1 + q.x * 1.4 - t * 0.10);
    float3 col = lerp(a, b, 0.32 + 0.38 * blend);

    float avgC = (col.r + col.g + col.b) / 3.0;
    col = max(lerp(avgC.xxx, col, 1.30), 0.0);

    // Four orbiting quadrant orbs, each sampling its spot on the cover.
    [unroll] for (int k = 0; k < 4; k++)
    {
        float fk = (float)k;
        float ang = t * (0.11 + 0.02 * fk) + ph * 0.22 + fk * 1.5708;
        float2 orbPos = float2(
            cos(ang) * (0.42 + 0.09 * sin(t * 0.16 + fk)) * min(1.42, motion.w),
            sin(ang * 0.85 + fk) * (0.29 + 0.05 * cos(t * 0.13 + fk))
        );
        float edgeBias = smoothstep(0.04, 0.24, abs(orbPos.y));
        float2 sampleSpot = float2(
            0.5 + 0.28 * cos(fk * 1.5708 + t * 0.045),
            0.5 + 0.28 * sin(fk * 1.5708 - t * 0.038)
        );
        // One tap: the orb is a soft aura, so the blur below would be
        // invisible while costing eight more fetches per orb.
        float3 orbCol = hasArt
            ? sampleArt(sampleSpot)
            : lerp(stop2.rgb, stop3.rgb, 0.5 + 0.5 * sin(fk * 1.5708 + t * 0.045));
        float om = (orbCol.r + orbCol.g + orbCol.b) / 3.0;
        orbCol = max(lerp(om.xxx, orbCol, 1.65), 0.0);
        float d = length(q - orbPos);
        float aura = exp(-d * d * (6.2 - 1.4 * bass)) * (0.22 + 0.22 * warm + 0.14 * high);
        col += orbCol * aura * (0.50 + 0.50 * edgeBias);
    }

    float rim  = pow(max(1.0 - max(dot(N, V), 0.0), 0.0), 2.5);
    float spec = pow(max(dot(N, H), 0.0), 20.0);
    float3 sheenTint = normalize(max(a, b) + 0.08.xxx) * 0.80 + 0.20;
    col += sheenTint * (spec * (0.18 + 0.16 * warm) + rim * (0.10 + 0.10 * high));

    // Adaptive luma ceiling: bright covers keep their detail, dark ones lift.
    float luma = dot(col, float3(0.299, 0.587, 0.114));
    float targetLuma = min(luma, 0.36 + 0.15 * (1.0 - exp(-luma * 1.8)));
    col *= targetLuma / max(luma, 1e-4);

    float vig = 1.0 - 0.32 * smoothstep(0.35, 1.05, length(q));
    return col * vig;
}

/* ---------------- THEME 12: DRIFTING LANTERN MIST ------------------------- */
float3 themeLanternMist(float2 q, float t)
{
    float bass = saturate(levels[0].x * 0.45 + levels[0].y * 0.55);
    float warm = saturate(levels[0].z * 0.50 + levels[0].w * 0.65 + echoLife[0].w * echoAmp[0].w * 0.25);
    float high = saturate(levels[1].x * 0.60 + levels[1].y * 0.45 + echoLife[1].y * echoAmp[1].y * 0.25);
    float ph   = wave.y * 0.35;

    float3 NIGHT  = stop0.rgb;
    float3 INDIGO = stop1.rgb;
    float3 MAUVE  = stop2.rgb;
    float3 AMBER  = stop3.rgb;
    float3 GOLD   = float3(0.95, 0.80, 0.55);

    float y01 = saturate(q.y + 0.5);
    float3 col = lerp(INDIGO, NIGHT, smoothstep(0.25, 0.95, y01));
    col = lerp(col, MAUVE * 0.88, exp(-pow((y01 - 0.24) * 3.6, 2.0)) * (0.85 + 0.20 * bass));

    float mist = fbm(float2(q.x * 1.9 - t * 0.032 - ph * 0.08, q.y * 2.8 + 0.04 * sin(t * 0.08 + ph * 0.15)));
    col = lerp(col, lerp(INDIGO, MAUVE, 0.5), smoothstep(0.44, 0.78, mist) * 0.42);

    float m1 = -0.30 + 0.07 * sin(q.x * 2.6 + 0.8) + 0.035 * fbm(float2(q.x * 3.5, 1.2));
    float m2 = -0.37 + 0.06 * cos(q.x * 3.4 - 0.4) + 0.025 * fbm(float2(q.x * 5.0, 4.7));
    col = lerp(col, float3(0.06, 0.08, 0.15), 1.0 - smoothstep(m1 - 0.015, m1 + 0.015, q.y));
    col = lerp(col, float3(0.03, 0.04, 0.08), 1.0 - smoothstep(m2 - 0.012, m2 + 0.012, q.y));

    [unroll] for (int i = 0; i < 6; i++)
    {
        float fi = (float)i;
        float speed = 0.028 + 0.008 * hash12(float2(fi, 2.1));
        float ly = frac(hash12(float2(fi, 5.7)) + t * speed + ph * 0.02) * 1.2 - 0.6;
        float side = ((i & 1) == 0) ? -1.0 : 1.0;
        float lx = side * (0.26 + 0.28 * hash12(float2(fi, 9.3))) * min(1.4, motion.w)
                 + 0.04 * sin(t * 0.35 + fi * 1.7 + ph * 0.25);
        float d = length(q - float2(lx, ly));
        float fadeY = smoothstep(-0.55, -0.25, ly) * smoothstep(0.55, 0.20, ly);
        float ember = exp(-d * d * 240.0) * 0.75 + exp(-d * d * 28.0) * 0.22;
        col += lerp(AMBER, GOLD, 0.5 + 0.5 * sin(t * 0.6 + fi)) * ember * fadeY * (0.68 + 0.26 * warm);
    }

    float2 sc = floor(q * 19.0);
    float2 sf = frac(q * 19.0) - 0.5;
    float sr = hash12(sc);
    if (sr > 0.91 && y01 > 0.54)
    {
        float tw = 0.38 + 0.62 * sin(t * (1.2 + sr * 2.0) + sr * 20.0);
        col += GOLD * exp(-abs(sf.x) * 16.0 - abs(sf.y) * 16.0) * tw * (0.42 + 0.40 * high);
    }
    return col;
}

/* ---------------- THEME 13: NORDIC AURORA VEIL ---------------------------- */
float3 themeAurora(float2 q, float t)
{
    float bass = saturate(levels[0].x * 0.45 + levels[0].y * 0.55);
    float warm = saturate(levels[0].z * 0.50 + levels[0].w * 0.65 + echoLife[0].z * echoAmp[0].z * 0.25);
    float high = saturate(levels[1].x * 0.60 + levels[1].y * 0.50 + echoLife[1].x * echoAmp[1].x * 0.30);
    float ph   = wave.y * 0.35;

    float3 NIGHT  = stop0.rgb;
    float3 FJORD  = stop1.rgb;
    float3 JADE   = stop2.rgb;
    float3 VIOLET = stop3.rgb;

    float3 col = lerp(NIGHT, float3(0.05, 0.09, 0.14), saturate(0.5 - q.y));

    float2 sc = floor(q * 22.0 + float2(t * 0.015, 0.0));
    float2 sf = frac(q * 22.0 + float2(t * 0.015, 0.0)) - 0.5;
    float sr = hash12(sc);
    if (sr > 0.91)
    {
        float tw = 0.35 + 0.65 * sin(t * (1.1 + sr * 1.8) + sr * 40.0);
        col += float3(0.82, 0.90, 0.98) * exp(-abs(sf.x) * 17.0 - abs(sf.y) * 17.0) * tw * (0.38 + 0.36 * high);
    }

    [unroll] for (int k = 0; k < 2; k++)
    {
        float fk = (float)k;
        float bandY = (k == 0 ? 0.22 : -0.24) + 0.08 * sin(q.x * 2.1 + t * (0.09 + 0.03 * fk) + ph * 0.35 + fk * 2.0);
        float dy = q.y - bandY;
        float curtain = fbm(float2(q.x * 3.2 - t * (0.05 + 0.02 * fk) - ph * 0.12, q.y * 0.6 + t * 0.02));
        float curtainShape = exp(-dy * dy * (16.0 - 5.0 * curtain - 2.0 * bass)) * smoothstep(0.28, 0.75, curtain);
        float3 aurCol = lerp(FJORD, lerp(JADE, VIOLET, 0.5 + 0.5 * sin(q.x * 1.4 + t * 0.08 + ph * 0.2 + fk)), smoothstep(-0.08, 0.16, dy));
        col += aurCol * curtainShape * (0.64 + 0.28 * warm);
    }
    return col;
}

// ---------------------------------------------------------------------------
// Shared per-pixel setup and post.
// ---------------------------------------------------------------------------

// What every entry point derives first: the reduced-motion flag, the
// animation time (zero under reduced motion) and the centred, aspect-corrected
// coordinate the looks draw in.
struct Ctx
{
    bool reduced;
    float t;
    float2 q;
};

Ctx context(VSOut i)
{
    Ctx c;
    c.reduced = flags.x > 0.5;
    c.t = c.reduced ? 0.0 : motion.x;
    c.q = (i.uv - 0.5) * float2(motion.w, 1.0);
    return c;
}

// The preview's y-up space: +y up while D3D's uv is top-down.
float2 preview_q(Ctx c)
{
    return float2(c.q.x, -c.q.y);
}

float grain_at(float2 pos)
{
    return frac(52.982 * frac(dot(floor(pos), float2(0.06711056, 0.00583715)))) - 0.5;
}

// The preview themes' shared post: ACES, the 0.85 ceiling, the centre
// reading-band mask and screen-space grain.
float4 preview_out(VSOut i, float2 q, float3 col, float3 darkFloor)
{
    col = (col * (2.51 * col + 0.03)) / (col * (2.43 * col + 0.59) + 0.14);
    col = clamp(col, 0.0, 0.85);
    float mask = smoothstep(0.025, 0.21, abs(q.y));
    float3 outCol = lerp(darkFloor, col, 0.24 + 0.76 * mask);
    outCol += grain_at(i.pos.xy) * 0.022;
    return float4(clamp(outCol, 0.0, 1.0), 1);
}

// ---------------------------------------------------------------------------
// Per-theme entry points, in THEMES order (themes.rs).
// ---------------------------------------------------------------------------

/* 0: Blurry · Riso Halftone */
float4 PSRiso(VSOut i) : SV_Target
{
    Ctx c = context(i);
    float2 uv_warped = c.reduced
        ? c.q
        : c.q + flow_warp(c.q, c.t) + radial_bass_surge(c.q, motion.y, motion.z);
    float n = 0.48
        + 0.25 * sin(3.0 * uv_warped.x + c.t) * cos(4.0 * uv_warped.y - c.t)
        + 0.21 * cos(2.0 * uv_warped.x + 4.0 * uv_warped.y + c.t)
        + 0.08 * sin(5.0 * uv_warped.x - 3.0 * uv_warped.y - c.t);
    float rim = smoothstep(0.07, 0.47, abs(c.q.y));
    float pulse = c.reduced ? 0.0 : motion.z * (1.0 - motion.y);
    float2 px = floor(i.pos.xy);
    float noise = grain_at(px);
    // A diagonal screen printed over a soft two-ink wash.
    float2 cell = frac(float2(px.x + px.y, px.y - px.x) / 12.0) - 0.5;
    float wave = saturate(n + pulse * 0.20);
    float radius = 0.12 + 0.34 * wave;
    float dots = 1.0 - smoothstep(radius - 0.055, radius + 0.055, length(cell));
    float3 pigment = gradient(0.66 * smoothstep(0.28, 0.82, wave));
    float3 col = lerp(stop3.rgb, pigment, (0.17 + 0.76 * dots) * (0.20 + 0.80 * rim)) + noise * 0.028;
    return float4(saturate(col), 1.0);
}

/* 1: ASCII · Night */
float4 PSNight(VSOut i) : SV_Target
{
    Ctx c = context(i);
    float2 px = floor(i.pos.xy);
    float rim = smoothstep(0.07, 0.47, abs(c.q.y));
    float pulse = c.reduced ? 0.0 : motion.z * (1.0 - motion.y);
    // Fixed 5x7 glyphs scaled to 10x14 pixels, animated luminance.
    float2 cell = floor(px / float2(12, 16));
    float2 uv = (cell * float2(12, 16) + float2(6, 8)) * float2(ddx(i.uv.x), ddy(i.uv.y));
    float2 s = (uv - 0.5) * float2(motion.w, 1.0);
    if (!c.reduced) s += radial_bass_surge(s, motion.y, motion.z);
    float band = s.y + 0.27 * sin(3.7 * s.x + c.t) + 0.15 * cos(6.0 * s.x - c.t);
    float lum = saturate(0.17 + 0.77 * exp(-32.0 * band * band) + pulse * 0.23);
    float2 g = floor((px - cell * float2(12, 16)) * 0.5);
    float2 d = abs(g - float2(2, 3));
    bool glyph = lum < 0.31 ? (d.x == 0 && g.y == 5) :
                 lum < 0.48 ? (d.x == 0 && d.y == 2) :
                 lum < 0.65 ? (d.x + d.y <= 2 && min(d.x, d.y) == 0) :
                 lum < 0.81 ? (d.x == d.y) : (d.x == 1 || d.y == 1);
    float mask = (glyph && g.x < 5 && g.y < 7) ? 1.0 : 0.0;
    float3 col = lerp(stop0.rgb, gradient(lum), (0.09 + 0.85 * mask) * (0.21 + 0.79 * rim));
    return float4(saturate(col), 1.0);
}

/* 2: Tide · Liquid Beats */
float4 PSTide(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    return float4(saturate(tide(c.q, c.t)), 1);
}

/* 3: Speaker Liquid */
float4 PSSpeaker(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 rgb = speaker(2 * c.q);
    float mask = smoothstep(0.025, 0.22, abs(c.q.y));
    return float4(saturate(lerp(stop0.rgb, rgb, 0.22 + 0.78 * mask) + grain_at(i.pos.xy) * 0.025), 1);
}

/* 4: Smoke Ring */
float4 PSSmoke(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    // Smoke Ring keeps its post: filmic curve, 0.82 ceiling, centre
    // reading-band mask and grain.
    float3 ring = smokeRing(float2(c.q.x / min(1.48, motion.w), c.q.y));
    ring = (ring * (2.51 * ring + 0.03)) / (ring * (2.43 * ring + 0.59) + 0.14);
    ring = clamp(ring, 0.0, 0.82);
    float mask = smoothstep(0.025, 0.21, abs(c.q.y));
    return float4(saturate(lerp(stop0.rgb, ring, 0.24 + 0.76 * mask) + grain_at(i.pos.xy) * 0.022), 1);
}

/* 5: Chromatic ASCII · Velvet Horizon */
float4 PSHorizon(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themeAscii(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}

/* 6: Prismatic Silk */
float4 PSPrismaticSilk(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themePrismaticSilk(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}

/* 7: Caesar Burgundy Silk */
float4 PSCaesarSilk(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themeCaesarSilk(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}

/* 8: Painted Sky · Starlight Clouds */
float4 PSPaintedClouds(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themePaintedClouds(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}

/* 9: Album Art · Liquid Prism */
float4 PSAlbumArt(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themeAlbumArt(preview_q(c), wave.x);
    // The album look keeps its own darker floor under the reading band.
    return preview_out(i, c.q, col, col * 0.38);
}

/* 10: Drifting Lantern Mist */
float4 PSLanternMist(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themeLanternMist(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}

/* 11: Nordic Aurora Veil */
float4 PSAurora(VSOut i) : SV_Target
{
    Ctx c = context(i);
    if (c.reduced) return float4(stop0.rgb, 1);
    float3 col = themeAurora(preview_q(c), wave.x);
    return preview_out(i, c.q, col, stop0.rgb);
}
