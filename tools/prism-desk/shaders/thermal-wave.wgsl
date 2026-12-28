// Thermal Wave: live topographic heat map driven by GPU temperature and load.
struct Uniforms {
    resolution: vec2<f32>,
    time: f32,
    audio_rms: f32,
    audio_peak: f32,
    stereo_width: f32,
    beat: f32,
    gpu_temp_norm: f32,
    gpu_util: f32,
    ai_active: f32,
}

@group(0) @binding(0) var<uniform> u: Uniforms;

// Read by prism-desk to colour the LEDs.
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.03, 0.12, 0.30);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.05, 0.60, 0.65);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(1.00, 0.45, 0.05);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(1.00, 0.90, 0.55);

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

fn hash(p: vec2<f32>) -> f32 {
    var q = fract(vec3<f32>(p.xyx) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

fn noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let s = f * f * (3.0 - 2.0 * f);
    return mix(
        mix(hash(i), hash(i + vec2<f32>(1.0, 0.0)), s.x),
        mix(hash(i + vec2<f32>(0.0, 1.0)), hash(i + vec2<f32>(1.0, 1.0)), s.x),
        s.y,
    );
}

fn fbm(p0: vec2<f32>) -> f32 {
    var p = p0;
    var amp = 0.5;
    var sum = 0.0;
    for (var i = 0; i < 5; i++) {
        sum += amp * noise(p);
        p = mat2x2<f32>(1.6, 1.2, -1.2, 1.6) * p;
        amp *= 0.5;
    }
    return sum;
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = (pos.xy - 0.5 * u.resolution) / min(u.resolution.x, u.resolution.y);
    let t = u.time * (0.03 + 0.09 * u.gpu_util);

    var field = fbm(uv * 1.7 + vec2<f32>(t, t * 0.6) + 0.8 * fbm(uv * 2.4 - vec2<f32>(t, 0.0)));
    let r = length(uv);
    field += 0.035 * u.beat * sin(r * 34.0 - u.time * 9.0) * exp(-r * 1.8);
    field += 0.012 * u.audio_rms * sin(uv.x * 14.0 + u.time * 2.0);

    let heat = clamp((field - 0.5) * 1.7 + u.gpu_temp_norm, 0.0, 1.0);
    var col = mix(PALETTE_LOW, PALETTE_MID, smoothstep(0.05, 0.50, heat));
    col = mix(col, PALETTE_HIGH, smoothstep(0.50, 0.85, heat));
    col = mix(col, PALETTE_BEAT, smoothstep(0.88, 1.0, heat));

    let bands = field * 22.0;
    let aa = 22.0 * 1.6 / min(u.resolution.x, u.resolution.y);
    let line = 1.0 - smoothstep(aa, aa * 2.5, abs(fract(bands) - 0.5));
    let major = step(abs(floor(bands) % 4.0), 0.5);
    var out = col * (0.16 + 0.10 * floor(fract(bands * 0.5) * 2.0));
    out += col * line * (0.55 + 0.45 * major + 0.6 * u.beat);

    // Sweep line while a local model is generating.
    let sweep = fract(u.time * 0.18) * 2.4 - 1.2;
    out += PALETTE_BEAT * u.ai_active * exp(-abs(uv.x - sweep) * 24.0) * (0.15 + line);
    out *= 1.0 - 0.3 * r * r;
    return vec4<f32>(out, 1.0);
}
