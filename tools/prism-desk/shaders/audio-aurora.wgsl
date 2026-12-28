// Audio Aurora: Lofoten Islands 4K Northern Lights, snow-lit alpine peaks,
// Nordic conifer banks, meteor streaks, pinpoint blackbody stars, and fjord reflection.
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
const PALETTE_LOW: vec3<f32> = vec3<f32>(0.02, 0.38, 0.50);
const PALETTE_MID: vec3<f32> = vec3<f32>(0.12, 0.98, 0.56);
const PALETTE_HIGH: vec3<f32> = vec3<f32>(0.58, 0.26, 0.96);
const PALETTE_BEAT: vec3<f32> = vec3<f32>(0.80, 1.00, 0.80);

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(vec3<f32>(p.xyx) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

fn hash23(p: vec2<f32>) -> vec3<f32> {
    var q = fract(vec3<f32>(p.xyx) * vec3<f32>(0.1031, 0.1030, 0.0973));
    q += dot(q, q.yxz + 33.33);
    return fract((q.xxy + q.yzz) * q.zyx);
}

fn noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let s = f * f * (3.0 - 2.0 * f);
    return mix(
        mix(hash21(i), hash21(i + vec2<f32>(1.0, 0.0)), s.x),
        mix(hash21(i + vec2<f32>(0.0, 1.0)), hash21(i + vec2<f32>(1.0, 1.0)), s.x),
        s.y,
    );
}

fn fbm4(p0: vec2<f32>) -> f32 {
    var p = p0;
    var amp = 0.5;
    var sum = 0.0;
    for (var i = 0; i < 4; i++) {
        sum += amp * noise(p);
        p = mat2x2<f32>(1.62, 1.18, -1.18, 1.62) * p;
        amp *= 0.5;
    }
    return sum;
}

fn ridged_fbm(p0: vec2<f32>) -> f32 {
    var p = p0;
    var amp = 0.54;
    var sum = 0.0;
    var prev = 1.0;
    for (var i = 0; i < 4; i++) {
        let n = 1.0 - abs(noise(p) * 2.0 - 1.0);
        let sq = n * n;
        sum += sq * amp * prev;
        prev = clamp(sq * 1.35, 0.25, 1.0);
        p = mat2x2<f32>(1.72, 1.24, -1.24, 1.72) * p;
        amp *= 0.48;
    }
    return sum;
}

// Sub-pixel circular starfield layer (no square/block pixels at any DPI).
fn star_layer(
    uv_aspect: vec2<f32>,
    density: f32,
    px_scale: f32,
    threshold: f32,
    sparkle_spikes: f32,
    seed_offset: vec2<f32>,
) -> vec3<f32> {
    let grid = uv_aspect * density + seed_offset;
    let cell = floor(grid);
    let f = fract(grid);
    let rnd = hash23(cell);

    if (rnd.z < threshold) {
        return vec3<f32>(0.0);
    }

    let center = vec2<f32>(0.22) + 0.56 * rnd.xy;
    let delta_px = (f - center) * (px_scale / density);
    let d2 = dot(delta_px, delta_px);

    let r_fade = smoothstep(5.0, 0.35, sqrt(d2));
    let core = exp(-d2 * 1.55) + 0.24 * exp(-d2 * 0.28);
    var intensity = core * r_fade;

    if (sparkle_spikes > 0.0) {
        let sx = exp(-abs(delta_px.y) * 2.6) * exp(-abs(delta_px.x) * 0.30);
        let sy = exp(-abs(delta_px.x) * 2.6) * exp(-abs(delta_px.y) * 0.30);
        intensity += (sx + sy) * 0.34 * smoothstep(10.0, 1.0, abs(delta_px.x) + abs(delta_px.y));
    }

    let twinkle = 0.76 + 0.24 * sin(u.time * (1.1 + rnd.x * 2.2) + rnd.y * 6.2831);
    let mag = smoothstep(threshold, 1.0, rnd.z);
    let star_col = mix(
        mix(vec3<f32>(0.68, 0.85, 1.00), vec3<f32>(0.97, 0.98, 1.00), rnd.x),
        vec3<f32>(1.00, 0.86, 0.66),
        smoothstep(0.66, 1.0, rnd.y),
    );
    return star_col * intensity * twinkle * (0.24 + 0.88 * mag);
}

// Periodic shooting star / meteor streaking cleanly across the upper sky.
fn meteor(uv_a: vec2<f32>, aspect: f32) -> vec3<f32> {
    let period = 14.0;
    let cycle = floor(u.time / period);
    let phase = fract(u.time / period);
    // Visible only during the first ~9% of the cycle (~1.25s)
    if (phase > 0.09) {
        return vec3<f32>(0.0);
    }
    let prog = phase / 0.09;
    let seed = hash23(vec2<f32>(cycle * 1.73, 9.14));
    let start = vec2<f32>((0.18 + 0.64 * seed.x) * aspect, 0.64 + 0.26 * seed.y);
    let dir = normalize(vec2<f32>(mix(-0.85, 0.85, seed.z), -0.45 - 0.30 * seed.y));
    let travel = 0.36;
    let head = start + dir * (prog * travel);
    let tail_len = 0.095 * sin(prog * 3.14159);

    let rel = uv_a - head;
    let along = dot(rel, dir); // 0 at head, negative behind in tail
    let perp = length(rel - dir * along);

    if (along > 0.008 || along < -tail_len) {
        return vec3<f32>(0.0);
    }
    let tail_t = clamp(1.0 + along / max(tail_len, 0.001), 0.0, 1.0);
    let env = sin(prog * 3.14159);
    let core = exp(-perp * 850.0) * pow(tail_t, 2.2);
    let glow = exp(-perp * 220.0) * pow(tail_t, 3.5) * 0.45;
    let col = mix(vec3<f32>(0.45, 0.85, 1.0), vec3<f32>(1.0, 0.98, 0.92), tail_t);
    return col * (core + glow) * env * 1.45;
}

// Single flowing vertical aurora curtain with serpentine fold perspective & ionization gradient.
fn eval_curtain(
    uv: vec2<f32>,
    aspect: f32,
    idx: f32,
    base_h: f32,
    freq: f32,
    speed: f32,
    curtain_h: f32,
    energy: f32,
) -> vec3<f32> {
    let t = u.time * speed;
    let x = uv.x * aspect;
    let sw = 1.0 + 0.65 * u.stereo_width;

    // Organic undulating S-curve path across the sky (2-octave warp for lean ALU)
    let phase = idx * 2.37;
    let wp = vec2<f32>(x * 0.90 + idx * 5.3 - t * 0.14, idx * 3.1 + t * 0.08);
    let warp_y = ((noise(wp) * 0.65 + noise(wp * 2.13) * 0.35) - 0.5) * 0.14;
    let wave = sin(x * freq + t * 0.45 + phase) * 0.085 * sw
        + cos(x * freq * 0.52 - t * 0.28 + phase * 1.7) * 0.055
        + warp_y;

    // Derivative approximates optical fold tangent brightness (brightest at S-bends!)
    let dx = 0.014;
    let wave_r = sin((x + dx) * freq + t * 0.45 + phase) * 0.085 * sw
        + cos((x + dx) * freq * 0.52 - t * 0.28 + phase * 1.7) * 0.055;
    let slope = (wave_r - wave) / dx;
    let fold_boost = clamp(0.65 + abs(slope) * 0.90, 0.65, 1.65);

    let y_base = base_h + wave;
    let dy = uv.y - y_base;
    if (dy < -0.065 || dy > curtain_h * 1.9) {
        return vec3<f32>(0.0);
    }

    // Converge magnetic field lines gently toward overhead magnetic zenith
    let mag_x = x + dy * (x - 0.5 * aspect) * 0.26 + slope * 0.045;

    // Fine vertical filament pleats drifting slowly horizontally
    let p1 = noise(vec2<f32>(mag_x * 16.0 + idx * 17.0 - t * 0.22, dy * 1.2 + t * 0.14));
    let p2 = noise(vec2<f32>(mag_x * 42.0 - idx * 9.0 + t * 0.36, dy * 1.6 - t * 0.09));
    let rays = (0.36 + 0.64 * pow(p1, 1.35)) * (0.65 + 0.55 * p2);

    // Subtle secondary fold curl along curtain length
    let density_arc = smoothstep(0.14, 0.80, noise(vec2<f32>(mag_x * 1.35 + idx * 8.3 - t * 0.12, idx * 4.7)));

    // Soft feathered luminous lower skirt + smooth exponential upward decay
    let skirt = smoothstep(-0.048, 0.028, dy);
    let h_norm = clamp(max(dy, 0.0) / curtain_h, 0.0, 2.0);
    let body = skirt * exp(-h_norm * 2.10) * (0.50 + 0.80 * exp(-h_norm * 5.8));

    // Physical emission altitude gradient:
    // emerald floor -> electric teal -> amethyst violet -> upper crimson
    let col_skirt = mix(PALETTE_MID, PALETTE_BEAT, clamp(u.beat * 0.45 + 0.14 * p2, 0.0, 1.0));
    let col_mid = mix(PALETTE_LOW, PALETTE_MID, 0.48);
    let col_violet = mix(vec3<f32>(0.64, 0.24, 1.00), vec3<f32>(0.90, 0.18, 0.56), smoothstep(0.45, 1.0, h_norm));
    var tint = mix(col_skirt, col_mid, smoothstep(0.02, 0.24, h_norm));
    tint = mix(tint, col_violet, smoothstep(0.20, 0.72, h_norm));

    return tint * body * rays * density_arc * fold_boost * energy;
}

fn sky_and_aurora(
    uv: vec2<f32>,
    aspect: f32,
    px_y: f32,
    include_stars: bool,
) -> vec3<f32> {
    let uv_a = vec2<f32>(uv.x * aspect, uv.y);
    let h_grad = smoothstep(0.16, 0.96, uv.y);

    // Arctic twilight sky gradient
    var col = mix(
        vec3<f32>(0.010, 0.032, 0.062),
        vec3<f32>(0.002, 0.005, 0.018),
        h_grad,
    );

    // Subtle diagonal Milky Way dust glow + dark cosmic nebula veins (skip noise outside band)
    let mw = vec2<f32>(uv_a.x * 0.60 + uv.y * 0.80, uv.y * 0.60 - uv_a.x * 0.80);
    let mw_band = exp(-pow((mw.y + 0.12) * 3.0, 2.0));
    if (mw_band > 0.015 && uv.y > 0.18) {
        let mw_tex = fbm4(mw * 3.2 + vec2<f32>(2.4, -1.1));
        let mw_vein = 1.0 - smoothstep(0.42, 0.68, fbm4(mw * 7.5 + vec2<f32>(-3.0, 5.0))) * 0.55;
        col += vec3<f32>(0.024, 0.036, 0.080) * mw_band * smoothstep(0.30, 0.80, mw_tex) * mw_vein * smoothstep(0.18, 0.50, uv.y);
    }

    // Crisp sub-pixel pinpoint starfield + meteor streak
    let sky_mask = smoothstep(0.16, 0.42, uv.y);
    if (include_stars) {
        var stars = vec3<f32>(0.0);
        stars += star_layer(uv_a, 102.0, px_y, 0.928, 0.0, vec2<f32>(11.3, 4.7)) * 0.40;
        stars += star_layer(uv_a, 54.0, px_y, 0.956, 0.0, vec2<f32>(37.1, 19.8)) * 0.82;
        stars += star_layer(uv_a, 24.0, px_y, 0.979, 1.0, vec2<f32>(73.4, 51.2)) * 1.30;
        stars += meteor(uv_a, aspect);
        col += stars * sky_mask;
    }

    // 4 depth-layered flowing aurora curtains across the sky
    let energy = (0.78 + 0.62 * u.audio_rms + 0.40 * u.audio_peak) * (1.0 + 0.30 * u.beat);
    let base_h_boost = 0.22 * u.audio_rms + 0.04 * u.beat;

    var aur = vec3<f32>(0.0);
    aur += eval_curtain(uv, aspect, 0.0, 0.42, 1.35, 0.24, 0.26 + base_h_boost, 0.68 * energy);
    aur += eval_curtain(uv, aspect, 1.0, 0.52, 0.95, -0.19, 0.30 + base_h_boost, 0.54 * energy);
    aur += eval_curtain(uv, aspect, 2.0, 0.36, 1.75, 0.16, 0.22 + base_h_boost * 0.8, 0.45 * energy);
    aur += eval_curtain(uv, aspect, 3.0, 0.61, 0.72, 0.12, 0.32 + base_h_boost, 0.38 * energy);

    let zenith_fade = smoothstep(0.18, 0.34, uv.y);
    col += aur * zenith_fade;

    // Gentle green atmospheric scatter from aurora glow above mountains
    col += PALETTE_MID * (0.025 + 0.035 * u.audio_rms) * exp(-abs(uv.y - 0.32) * 5.0);

    // Subtle amethyst shimmer along upper edge when Qwen 4 / Ollama inference runs
    col += PALETTE_HIGH * u.ai_active * 0.11 * exp(-abs(uv.y - 0.95 + 0.012 * sin(uv_a.x * 3.8 - u.time * 1.6)) * 44.0);

    return col;
}

// Mountain ridge height + analytical slope for snow-dusted aurora illumination.
fn ridge_far_h(x: f32, shore: f32) -> f32 {
    return shore + 0.045 + 0.225 * ridged_fbm(vec2<f32>(x * 1.05 + 1.8, 3.4));
}

fn ridge_mid_h(x: f32, shore: f32) -> f32 {
    return shore + 0.020 + 0.155 * ridged_fbm(vec2<f32>(x * 1.75 + 7.3, 9.7));
}

fn ridge_near_h(x: f32, shore: f32) -> f32 {
    // Lowers gently toward screen center so fjord channel stays wide & dramatic
    let bank = smoothstep(0.15, 0.85, abs(x - 0.88));
    let base = shore + 0.003 + 0.095 * ridged_fbm(vec2<f32>(x * 2.55 + 14.2, 17.9)) * (0.45 + 0.55 * bank);
    // Subtle pine/spruce silhouettes along lower side banks only
    let tree_zone = smoothstep(0.32, 0.78, abs(x - 0.88));
    let cone = 1.0 - abs(fract(x * 68.0) * 2.0 - 1.0);
    let tree_var = hash21(vec2<f32>(floor(x * 68.0), 42.0));
    let trees = cone * (0.008 + 0.015 * step(0.32, tree_var) * tree_var) * tree_zone;
    return base + trees * smoothstep(shore + 0.06, shore, base);
}

fn landscape(uv: vec2<f32>, aspect: f32, px_y: f32, shore: f32, include_stars: bool) -> vec3<f32> {
    // Upper sky (> max peak height 0.49) skips all mountain noise immediately.
    if (uv.y > 0.49) {
        return sky_and_aurora(uv, aspect, px_y, include_stars);
    }

    let x = uv.x * aspect;
    let aa = 1.35 / px_y;

    let rn = ridge_near_h(x, shore);
    let near_col = vec3<f32>(0.002, 0.005, 0.009)
        + PALETTE_MID * 0.045 * smoothstep(rn - 0.005, rn, uv.y);
    if (uv.y < rn - aa) {
        return near_col;
    }
    let mask_near = 1.0 - smoothstep(rn - aa, rn + aa, uv.y);

    let rm = ridge_mid_h(x, shore);
    let mask_mid = 1.0 - smoothstep(rm - aa, rm + aa, uv.y);
    var mid_col = vec3<f32>(0.0);
    if (mask_mid > 0.001) {
        let rm_below = max(rm - uv.y, 0.0);
        let rm_gully = ridged_fbm(vec2<f32>(x * 6.5 - rm_below * 2.8 + 4.1, uv.y * 15.0));
        let snow_mid = smoothstep(0.32, 0.70, rm_gully * 0.78 + (uv.y - shore) * 2.4);
        mid_col = vec3<f32>(0.005, 0.011, 0.020)
            + snow_mid * vec3<f32>(0.028, 0.062, 0.076) * (1.0 + 0.35 * u.audio_rms)
            + PALETTE_MID * 0.065 * smoothstep(rm - 0.009, rm, uv.y) * (0.7 + 0.5 * u.audio_peak)
            + PALETTE_LOW * exp(-(uv.y - shore) * 22.0) * 0.055;
        if (uv.y < rm - aa) {
            return mix(mid_col, near_col, mask_near);
        }
    }

    let rf = ridge_far_h(x, shore);
    let mask_far = 1.0 - smoothstep(rf - aa, rf + aa, uv.y);
    var far_col = vec3<f32>(0.0);
    if (mask_far > 0.001) {
        let rf_below = max(rf - uv.y, 0.0);
        let rf_gully = ridged_fbm(vec2<f32>(x * 4.8 - rf_below * 2.6 + 1.9, uv.y * 12.0));
        let snow_far = smoothstep(0.28, 0.68, rf_gully * 0.78 + (uv.y - shore) * 2.0);
        let far_mist = exp(-(uv.y - shore) * 15.0) * 0.28;
        far_col = mix(
            vec3<f32>(0.008, 0.016, 0.030) + snow_far * vec3<f32>(0.035, 0.070, 0.095) * (1.0 + 0.35 * u.audio_peak),
            vec3<f32>(0.020, 0.072, 0.092) + PALETTE_LOW * 0.08,
            far_mist,
        ) + PALETTE_MID * 0.045 * smoothstep(rf - 0.012, rf, uv.y);
        if (uv.y < rf - aa) {
            var c = mix(far_col, mid_col, mask_mid);
            return mix(c, near_col, mask_near);
        }
    }

    var col = sky_and_aurora(uv, aspect, px_y, include_stars);
    col = mix(col, far_col, mask_far);
    col = mix(col, mid_col, mask_mid);
    col = mix(col, near_col, mask_near);
    return col;
}

// Lightweight lake reflection pass: reflects primary aurora curtains & mountain silhouette.
fn reflect_water(uv: vec2<f32>, aspect: f32, shore: f32) -> vec3<f32> {
    let x = uv.x * aspect;
    let base_sky = mix(
        vec3<f32>(0.010, 0.032, 0.062),
        vec3<f32>(0.002, 0.005, 0.018),
        smoothstep(0.16, 0.96, uv.y),
    );
    let energy = (0.82 + 0.62 * u.audio_rms + 0.40 * u.audio_peak) * (1.0 + 0.30 * u.beat);
    let h_boost = 0.22 * u.audio_rms + 0.04 * u.beat;
    var aur = eval_curtain(uv, aspect, 0.0, 0.42, 1.35, 0.24, 0.26 + h_boost, 0.72 * energy)
        + eval_curtain(uv, aspect, 1.0, 0.52, 0.95, -0.19, 0.30 + h_boost, 0.58 * energy);
    let sky_col = base_sky + aur * smoothstep(0.18, 0.34, uv.y)
        + PALETTE_MID * (0.025 + 0.035 * u.audio_rms) * exp(-abs(uv.y - 0.32) * 5.0);

    let rf = ridge_far_h(x, shore);
    if (uv.y < rf) {
        return mix(vec3<f32>(0.008, 0.020, 0.034), sky_col, 0.16);
    }
    return sky_col;
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let aspect = u.resolution.x / max(u.resolution.y, 1.0);
    let px_y = max(u.resolution.y, 1.0);
    let uv = vec2<f32>(pos.x / max(u.resolution.x, 1.0), 1.0 - pos.y / px_y);
    let x = uv.x * aspect;

    let shore = 0.21;
    var col: vec3<f32>;

    if (uv.y < shore) {
        // Fast mirror fjord reflection
        let depth = shore - uv.y;
        let ripple = sin(x * 19.0 + depth * 185.0 - u.time * 1.35) * 0.52
            + (noise(vec2<f32>(x * 8.5, depth * 150.0 - u.time * 0.85)) - 0.5);
        let amp = (0.005 + 0.008 * clamp(u.beat + u.audio_rms * 0.5, 0.0, 1.4)) * smoothstep(0.0, 0.045, depth);
        let refl_uv = vec2<f32>(
            clamp(uv.x + ripple * amp, 0.0, 1.0),
            clamp(shore + depth * 1.95 + ripple * amp * 0.7, shore + 0.002, 0.98),
        );
        let refl_scene = reflect_water(refl_uv, aspect, shore);
        let fresnel = 0.42 + 0.38 * smoothstep(0.19, 0.0, depth);
        let shimmer = 1.0 + 0.22 * max(ripple, 0.0) * smoothstep(0.18, 0.0, depth);
        col = vec3<f32>(0.002, 0.008, 0.015) + refl_scene * fresnel * shimmer * 0.68;

        // Subtle glacial shoreline glow & waterline crispness
        col += mix(PALETTE_LOW, PALETTE_MID, 0.4) * 0.075 * exp(-depth * 85.0);
    } else {
        col = landscape(uv, aspect, px_y, shore, true);
    }

    // Subtle ember shimmer along far shoreline if GPU runs hot (>65% normalized temp)
    col += vec3<f32>(0.22, 0.04, 0.02) * smoothstep(0.65, 1.0, u.gpu_temp_norm) * exp(-abs(uv.y - shore) * 10.0);

    // ACES Filmic tone mapping
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d_tone = 0.59;
    let e = 0.14;
    let hdr = max(col, vec3<f32>(0.0));
    var out_col = clamp((hdr * (a * hdr + b)) / (hdr * (c * hdr + d_tone) + e), vec3<f32>(0.0), vec3<f32>(1.0));

    // Triangular sub-LSB dither for smooth midnight sky gradients
    let n1 = hash21(pos.xy + fract(u.time) * 17.3);
    let n2 = hash21(pos.xy + vec2<f32>(41.7, 13.9) - fract(u.time) * 11.1);
    let dither = (n1 - n2) * (0.65 / 255.0);
    out_col = clamp(out_col + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0));

    return vec4<f32>(out_col, 1.0);
}
