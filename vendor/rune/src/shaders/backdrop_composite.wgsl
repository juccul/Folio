// Draws a blurred backdrop (`backdrop_blur.wgsl`'s half-resolution result) inside a backdrop
// blur record's rounded rect, cut by its clip, at its opacity (`fill.a`). Group 0 is the uber
// shader's, so the record lands in whichever target (frame or isolated layer) is being drawn.
// Prepended with `clip.wgsl`.

struct Globals {
    viewport: vec2<f32>,
    pad: vec2<f32>,
    flags: vec4<f32>,
};

@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(3) var<uniform> projection: vec4<f32>;
@group(1) @binding(0) var blurred: texture_2d<f32>;
@group(1) @binding(1) var smp: sampler;

struct Level {
    w: vec4<f32>,
    region: vec4<f32>,
    map: vec4<f32>,
    // The pyramid's window origin xy and extent zw, in device pixels.
    place: vec4<f32>,
};
@group(1) @binding(2) var<uniform> u: Level;

struct In {
    @builtin(vertex_index) vi: u32,
    @location(0) rect: vec4<f32>,
    @location(1) radii: vec4<f32>,
    @location(2) fill: vec4<f32>,
    @location(6) clip: vec4<f32>,
    @location(7) fade: vec4<u32>,
};

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) rect: vec4<f32>,
    @location(1) @interpolate(flat) radii: vec4<f32>,
    @location(2) @interpolate(flat) alpha: f32,
    @location(3) @interpolate(flat) clip: vec4<f32>,
    @location(4) @interpolate(flat) fade: vec4<u32>,
    // Folio: the tint's alpha at the rect's top and bottom edges (see `fs`).
    @location(5) @interpolate(flat) tint: vec2<f32>,
};

@vertex
fn vs(i: In) -> Out {
    let corner = vec2<f32>(f32(i.vi & 1u), f32(i.vi >> 1u));
    let p = i.rect.xy - vec2<f32>(1.0) + corner * (i.rect.zw + vec2<f32>(2.0));
    let size_px = select(g.viewport, projection.zw, projection.z > 0.0);
    let local = p - projection.xy;
    var o: Out;
    o.pos = vec4<f32>(local.x / size_px.x * 2.0 - 1.0, 1.0 - local.y / size_px.y * 2.0, 0.0, 1.0);
    o.rect = i.rect;
    o.radii = i.radii;
    o.alpha = i.fill.a;
    o.clip = i.clip;
    o.fade = i.fade;
    o.tint = i.fill.xy;
    return o;
}

@fragment
fn fs(i: Out) -> @location(0) vec4<f32> {
    // Fragment position is the rasterizer's exact pixel centre; interpolated quad coordinates
    // drift by subpixel ULPs on D3D12, leaving top/left edge coverage below 1.0 in Rgba16Float
    // layers and shifting blur pyramid sample UVs.
    let screen = i.pos.xy + projection.xy;
    let half = i.rect.zw * 0.5;
    let d = sd_rounded(screen - (i.rect.xy + half), half, i.radii);
    let cov = clamp(0.5 - d, 0.0, 1.0) * clip_alpha_stops(screen, i.clip, i.fade, g.flags.zw) * i.alpha;
    var col = textureSampleLevel(blurred, smp, (screen - u.place.xy) / u.place.zw, 0.0);
    // Folio: dither the smooth (16-bit) blur before the 8-bit target rounds it into bands.
    // Triangular noise of +-1 step, scaled up by what the tint drawn next lets through
    // (1 - its alpha), so about one step of noise reaches the screen.
    let t = clamp((screen.y - i.rect.y) / max(i.rect.w, 1.0), 0.0, 1.0);
    let through = max(1.0 - mix(i.tint.x, i.tint.y, t), 1.0 / 16.0);
    let p = floor(screen);
    let n = ign(p) + ign(p + vec2<f32>(37.0, 17.0)) - 1.0;
    col = vec4<f32>(col.rgb + vec3<f32>(n / (255.0 * through)) * col.a, col.a);
    return col * cov;
}

// Interleaved gradient noise (Jimenez 2014): uniform in [0, 1) per pixel, no texture.
fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}
