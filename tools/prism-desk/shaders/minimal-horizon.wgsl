// Minimal Horizon: quiet dusk gradient, one sun and a single waveform.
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
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.07, 0.09, 0.18);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.45, 0.27, 0.42);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(0.96, 0.62, 0.44);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(1.00, 0.86, 0.66);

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
    let px = 1.0 / min(u.resolution.x, u.resolution.y);
    let uv = vec2<f32>(pos.x - 0.5 * u.resolution.x, 0.62 * u.resolution.y - pos.y) * px;
    var col: vec3<f32>;
    if (uv.y > 0.0) {
        col = mix(PALETTE_HIGH * 0.85, PALETTE_MID, smoothstep(0.0, 0.16, uv.y));
        col = mix(col, PALETTE_LOW, smoothstep(0.10, 0.55, uv.y));
        let d = length(uv - vec2<f32>(0.0, 0.17));
        let radius = 0.085 + 0.006 * u.audio_rms;
        col = mix(col, PALETTE_BEAT, 1.0 - smoothstep(radius - px, radius + px, d));
        col += PALETTE_BEAT * exp(-max(d - radius, 0.0) * 14.0) * (0.10 + 0.20 * u.beat);
        let ring = 1.0 - smoothstep(px, 2.5 * px, abs(d - radius - 0.035));
        col += PALETTE_BEAT * ring * u.ai_active * (0.25 + 0.2 * sin(u.time * 3.0));
    } else {
        col = mix(PALETTE_LOW * 0.75, PALETTE_LOW * 0.25, smoothstep(0.0, 0.45, -uv.y));
        let glint = exp(-abs(uv.x) * (16.0 + 90.0 * -uv.y));
        let chop = step(0.45, noise(vec2<f32>(uv.x * 18.0, uv.y * 210.0 + u.time * 0.6)));
        col += PALETTE_HIGH * glint * chop * 0.45;
    }
    let envelope = exp(-uv.x * uv.x * 5.0) * (0.004 + 0.040 * u.audio_peak + 0.018 * u.beat);
    let wave = envelope * (sin(uv.x * 34.0 - u.time * 2.4) + 0.5 * sin(uv.x * 71.0 + u.time * (3.0 + u.stereo_width)));
    let line = 1.0 - smoothstep(0.6 * px, 2.0 * px, abs(uv.y - wave));
    let tint = mix(PALETTE_BEAT, vec3<f32>(1.0, 0.35, 0.2), smoothstep(0.55, 1.0, u.gpu_temp_norm));
    col = mix(col, tint, line * 0.9);
    // Faint load gauge along the bottom edge.
    let gy = u.resolution.y - pos.y;
    if (gy < 3.0 && pos.x < u.resolution.x * u.gpu_util) {
        col = mix(col, PALETTE_HIGH, 0.6);
    }
    col += (hash(pos.xy) - 0.5) / 255.0;
    return vec4<f32>(col, 1.0);
}
