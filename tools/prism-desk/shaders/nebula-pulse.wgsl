// Nebula Pulse: domain-warped gas clouds that bloom on the beat.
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
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.10, 0.05, 0.32);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.55, 0.12, 0.70);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(0.10, 0.75, 0.95);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(1.00, 0.45, 0.85);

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

fn stars(p: vec2<f32>, density: f32) -> f32 {
    let cell = floor(p * density);
    let local = fract(p * density) - 0.5;
    let h = hash(cell);
    let twinkle = 0.6 + 0.4 * sin(u.time * (1.0 + h * 3.0) + h * 40.0);
    return step(0.965, h) * (1.0 - smoothstep(0.02, 0.14, length(local))) * twinkle;
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = (pos.xy - 0.5 * u.resolution) / min(u.resolution.x, u.resolution.y);
    let t = u.time * (0.035 + 0.02 * u.ai_active);
    let p = uv * (2.2 - 0.25 * u.audio_rms);

    let w = vec2<f32>(fbm(p + vec2<f32>(t, -t)), fbm(p + vec2<f32>(5.2 - t, 1.3 + t)));
    let n = fbm(p + 2.6 * w + vec2<f32>(t * 0.5, 0.0));
    let core = exp(-dot(uv, uv) * (4.5 - 2.5 * u.audio_peak));

    var col = vec3<f32>(0.008, 0.006, 0.022);
    col = mix(col, PALETTE_LOW, smoothstep(0.22, 0.62, n));
    col = mix(col, PALETTE_MID, smoothstep(0.45, 0.80, n) * (0.55 + 0.45 * w.x));
    col += PALETTE_HIGH * pow(smoothstep(0.42, 0.90, w.y * n * 1.7), 2.0) * (0.45 + 0.8 * u.audio_rms);
    col += PALETTE_BEAT * core * (0.08 + 0.55 * u.beat) * (0.4 + n);
    col += PALETTE_HIGH * u.ai_active * core * 0.18 * (0.5 + 0.5 * sin(length(uv) * 28.0 - u.time * 4.0));
    col = mix(col, col * vec3<f32>(1.25, 0.85, 0.75), smoothstep(0.6, 1.0, u.gpu_temp_norm));
    col += vec3<f32>(stars(uv, 38.0) + 0.6 * stars(uv + 11.0, 85.0)) * (0.7 + u.beat * 0.6);
    col *= 1.0 - 0.28 * dot(uv, uv);
    return vec4<f32>(col / (1.0 + 0.25 * col), 1.0);
}
