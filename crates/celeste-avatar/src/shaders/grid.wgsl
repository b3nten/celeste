// Character-grid pass for the Ada portrait.
//
// The CPU paints the 336×372 vector scene (the canvas); this shader turns it
// into the 112×62 grid of 8×16 character cells, exactly like the demo's
// `characters()` loop: average a 3×6 block of scene samples, add film grain,
// quantize to a shade level, then draw the 8×16 pixel mask for that level in
// ink/background colors derived from the cell. No font or glyph atlas is
// needed for the block ramp.
//
// `params.mode.x` selects the view: 0 = shade-block grid (░▒▓█), 1 = the raw
// 336×372 vector scene (bilinear, for inspecting the painting underneath).
// A future pixel-art cell style can be added as another branch of
// `cell_mask()` without touching the sampling/quantization above it.

struct GridParams {
    // x: 0 = shade blocks (░▒▓█), 1 = raw vector scene, 2+ reserved.
    mode: vec4<f32>,
}

@group(2) @binding(0) var<uniform> params: GridParams;
@group(2) @binding(1) var scene_tex: texture_2d<f32>;
@group(2) @binding(2) var grain_tex: texture_2d<f32>;

const COLS: i32 = 112;
const ROWS: i32 = 62;

// The 8×16 pixel mask for shade level `idx` (0..=4), as a coverage 0..1.
// These are the demo's exact `masks.blk` patterns:
//   0: all off (space)
//   1: light shade  (2×2 dots, staggered every other row pair)
//   2: medium shade (checkerboard)
//   3: dark shade   (everything except the light-shade dots)
//   4: full block
fn block_mask(idx: i32, lx: i32, ly: i32) -> f32 {
    if (idx <= 0) {
        return 0.0;
    }
    if (idx >= 4) {
        return 1.0;
    }
    let offset = select(0, 2, (ly % 4) != 0);
    let col = (lx + offset) % 4;
    if (idx == 1) {
        let on = (ly % 2) == 0 && (col == 0 || col == 1);
        return select(0.0, 1.0, on);
    }
    if (idx == 2) {
        return select(0.0, 1.0, ((lx + ly) % 2) != 0);
    }
    // idx == 3
    let off = (ly % 2) == 0 && col == 0;
    return select(1.0, 0.0, off);
}

fn cell_mask(mode: f32, idx: i32, lx: i32, ly: i32) -> f32 {
    // Add future styles here (e.g. mode 2 = pixel art sprites).
    _ = mode;
    return block_mask(idx, lx, ly);
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(lo, hi, c > vec3<f32>(0.04045));
}

// Bevy's default mesh2d vertex shader writes uv at location 2.
struct FragmentInput {
    @location(2) uv: vec2<f32>,
}

@fragment
fn fragment(in: FragmentInput) -> @location(0) vec4<f32> {
    let uv = clamp(in.uv, vec2<f32>(0.0), vec2<f32>(0.999999));
    let mode = params.mode.x;

    // View 1: the raw vector scene, smoothly upscaled from 336×372. This is
    // the painting the character grid is derived from.
    if (mode > 0.5 && mode < 1.5) {
        let p = uv * vec2<f32>(336.0, 372.0) - vec2<f32>(0.5);
        let i = floor(p);
        let f = fract(p);
        let lo = vec2<i32>(0);
        let hi = vec2<i32>(335, 371);
        let p00 = clamp(vec2<i32>(i), lo, hi);
        let p10 = clamp(vec2<i32>(i) + vec2<i32>(1, 0), lo, hi);
        let p01 = clamp(vec2<i32>(i) + vec2<i32>(0, 1), lo, hi);
        let p11 = clamp(vec2<i32>(i) + vec2<i32>(1, 1), lo, hi);
        let c00 = textureLoad(scene_tex, p00, 0).rgb;
        let c10 = textureLoad(scene_tex, p10, 0).rgb;
        let c01 = textureLoad(scene_tex, p01, 0).rgb;
        let c11 = textureLoad(scene_tex, p11, 0).rgb;
        let c = mix(mix(c00, c10, f.x), mix(c01, c11, f.x), f.y);
        return vec4<f32>(srgb_to_linear(c), 1.0);
    }

    let cellf = uv * vec2<f32>(f32(COLS), f32(ROWS));
    let cell = vec2<i32>(floor(cellf));
    let local = fract(cellf);

    // Average the 3×6 scene samples belonging to this cell.
    var r = 0.0;
    var g = 0.0;
    var b = 0.0;
    for (var sy = 0; sy < 6; sy++) {
        for (var sx = 0; sx < 3; sx++) {
            let p = vec2<i32>(cell.x * 3 + sx, cell.y * 6 + sy);
            let s = textureLoad(scene_tex, p, 0).rgb * 255.0;
            r += s.r;
            g += s.g;
            b += s.b;
        }
    }
    r /= 18.0;
    g /= 18.0;
    b /= 18.0;

    let hi = max(r, max(g, b));
    let l = (hi * 0.6 + (r * 0.3 + g * 0.59 + b * 0.11) * 0.4) / 255.0;

    let n = 4.0;
    let grain = textureLoad(grain_tex, cell, 0).r;
    var v = 0.0;
    if (l >= 0.075) {
        // Shade blocks shimmer a little more than text ramps in the demo.
        v = max(0.0, l + grain * (0.2 - 0.16 * l));
    }
    let lo = select(1.0, 0.0, l < 0.085);
    let idxf = clamp(floor(pow(v, 1.05) * n + 0.5), lo, n);
    let idx = i32(idxf);

    let lx = i32(floor(local.x * 8.0));
    let ly = i32(floor(local.y * 16.0));
    let t = cell_mask(mode, idx, lx, ly);

    // The ink keeps the hue of the scene and is lifted, so density carries
    // the light; the empty background is tinted by the cell's average color.
    let lift = select(0.0, (hi + (255.0 - hi) * 0.42) / hi, hi > 0.0);
    let fr = min(255.0, r * lift);
    let fg = min(255.0, g * lift);
    let fb = min(255.0, b * lift);
    let br = 20.0 + r * 0.2;
    let bg = 18.0 + g * 0.2;
    let bb = 28.0 + b * 0.2;
    var rgb = vec3<f32>(20.0, 18.0, 28.0);
    if (idx != 0) {
        rgb = vec3<f32>(
            min(255.0, br + (fr - br) * t),
            min(255.0, bg + (fg - bg) * t),
            min(255.0, bb + (fb - bb) * t),
        );
    }
    // Scene texels and the demo's math are in sRGB; Bevy's camera expects
    // linear output, so convert back. The sRGB target encodes to the same
    // bytes the CPU character pass would have written.
    return vec4<f32>(srgb_to_linear(rgb / 255.0), 1.0);
}
