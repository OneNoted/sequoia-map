// Dual-atlas text shader. Each glyph is drawn twice from one instance: `vs_halo` with the halo
// atlas and colour, then `vs_fill` with the fill atlas and colour.

@group(1) @binding(0)
var glyph_texture: texture_2d<f32>;

@group(1) @binding(1)
var glyph_sampler: sampler;

struct VertexInput {
    @location(0) quad_pos: vec2<f32>,
    @location(1) rect: vec4<f32>,
    @location(2) uv_rect: vec4<f32>,
    @location(3) fill: vec4<f32>,
    @location(4) halo: vec4<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) threshold: f32,
};

@vertex
fn vs_fill(in: VertexInput) -> VertexOutput {
    return glyph(in, in.fill, 0.40);
}

@vertex
fn vs_halo(in: VertexInput) -> VertexOutput {
    return glyph(in, in.halo, 0.28);
}

fn glyph(in: VertexInput, color: vec4<f32>, distant_threshold: f32) -> VertexOutput {
    var out: VertexOutput;
    // Each glyph starts on a whole device pixel, the grid the camera moves the map on, so labels
    // slide with the map and keep one rasterization.
    let glyph_origin = (in.rect.xy * vp.scale + vp.offset) * vp.dpr;
    let screen = floor(glyph_origin + vec2<f32>(0.5, 0.5)) / vp.dpr + in.quad_pos * in.rect.zw * vp.scale;
    out.clip_position = screen_to_ndc(screen);
    out.uv = mix(in.uv_rect.xy, in.uv_rect.zw, in.quad_pos);
    out.color = color;
    out.threshold = mix(distant_threshold, 0.44, smoothstep(0.42, 0.60, vp.scale * max(1.0, vp.dpr)));
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // Derivative-aware alpha shaping to reduce grain/shimmer at distance while keeping edge contrast.
    let sampled_alpha = textureSample(glyph_texture, glyph_sampler, in.uv).a;
    let base_softness = 0.12;
    let adaptive = clamp(fwidth(sampled_alpha) * 1.25, 0.0, 0.10);
    let softness = clamp(base_softness + adaptive, 0.10, 0.22);
    let alpha = smoothstep(in.threshold - softness, in.threshold + softness, sampled_alpha) * in.color.a;
    return vec4<f32>(in.color.rgb, alpha);
}

@fragment
fn fs_readable_font(in: VertexOutput) -> @location(0) vec4<f32> {
    let coverage = textureSample(glyph_texture, glyph_sampler, in.uv).a;
    return vec4<f32>(in.color.rgb, smoothstep(0.0, 0.5, coverage) * in.color.a);
}
