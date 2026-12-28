// Cyber Grid: synthwave floor, striped sun and skyline equaliser.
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
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.04, 0.01, 0.16);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.95, 0.10, 0.60);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(0.05, 0.90, 0.95);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(1.00, 0.80, 0.20);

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

fn grid_line(v: f32, width: f32) -> f32 {
    let d = abs(fract(v - 0.5) - 0.5);
    return 1.0 - smoothstep(0.0, width, d);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let scale = min(u.resolution.x, u.resolution.y);
    let uv = vec2<f32>(pos.x - 0.5 * u.resolution.x, 0.56 * u.resolution.y - pos.y) / scale;
    var col: vec3<f32>;

    if (uv.y > 0.0) {
        col = mix(PALETTE_LOW * 1.6, vec3<f32>(0.008, 0.004, 0.035), smoothstep(0.0, 0.5, uv.y));
        col += vec3<f32>(step(0.988, hash(floor(uv * 160.0))) * smoothstep(0.15, 0.4, uv.y) * 0.7);

        let c = uv - vec2<f32>(0.0, 0.20);
        let radius = 0.19 + 0.018 * u.beat;
        let disc = 1.0 - smoothstep(radius - 0.003, radius + 0.003, length(c));
        let gap = step(fract(c.y * 26.0 - u.time * 0.4), clamp(0.55 - c.y * 4.0, 0.0, 0.75));
        let lower = step(c.y, 0.03);
        let sun = mix(PALETTE_MID, PALETTE_BEAT, clamp(c.y / radius * 0.5 + 0.5, 0.0, 1.0));
        col = mix(col, sun, disc * (1.0 - gap * lower));
        col += PALETTE_MID * exp(-max(length(c) - radius, 0.0) * 11.0) * (0.22 + 0.3 * u.audio_rms);

        // Skyline whose towers rise with the music.
        let id = floor(uv.x * 34.0);
        let h = hash(vec2<f32>(id, 3.0));
        let wave = 0.5 + 0.5 * sin(u.time * (1.5 + 3.0 * h) + id);
        let height = 0.015 + h * 0.055 + 0.11 * u.audio_peak * wave * smoothstep(0.1, 0.45, abs(uv.x));
        if (uv.y < height) {
            col = vec3<f32>(0.012, 0.005, 0.04) + PALETTE_HIGH * step(height - 0.004, uv.y) * 0.8;
        }
    } else {
        let depth = 0.16 / max(-uv.y, 0.0008);
        let x = uv.x * depth;
        let speed = u.time * (0.9 + 0.6 * u.gpu_util);
        let fade = exp(-depth * 0.12);
        let width = 0.014 * (1.0 + depth * 0.5);
        let lines = max(grid_line(x * 3.0, width * 2.0), grid_line(depth * 2.0 + speed, width * 2.0));
        col = vec3<f32>(0.01, 0.003, 0.035) + PALETTE_LOW * fade * 0.5;
        col = mix(col, mix(PALETTE_MID, PALETTE_HIGH, fade), lines * fade);
        let pulse = exp(-pow((depth - (1.0 - u.beat) * 9.0) * 2.2, 2.0)) * u.beat;
        col += PALETTE_BEAT * pulse * fade * 1.5;
        col += PALETTE_HIGH * u.ai_active * grid_line(x * 0.75, 0.03) * grid_line(depth - speed * 2.0, 0.25) * fade;
    }
    col += mix(PALETTE_MID, PALETTE_BEAT, u.gpu_temp_norm) * exp(-abs(uv.y) * 55.0) * (0.55 + 0.6 * u.beat);
    return vec4<f32>(col, 1.0);
}
