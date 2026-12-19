// Tile shader — textured quad.

struct TileRect {
    rect: vec4<f32>, // left, top, width, height (world coords)
};

@group(1) @binding(0)
var<uniform> tile_rect: TileRect;

@group(1) @binding(1)
var tile_texture: texture_2d<f32>;

@group(1) @binding(2)
var tile_sampler: sampler;

struct VertexInput {
    @location(0) quad_pos: vec2<f32>,
};

struct VertexOutput {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(vertex: VertexInput) -> VertexOutput {
    var out: VertexOutput;

    // Expand each tile quad by a tiny amount to avoid sub-pixel seams
    // between adjacent tiles on some WebGL compositors (notably Gecko). The texture
    // coordinates extend with it, so texels stay on their blocks; the clamped edge texel
    // fills the overlap.
    let pad_world = min(0.49, 0.5 / max(vp.scale, 0.001));
    let pad_sign = vertex.quad_pos * 2.0 - vec2<f32>(1.0, 1.0);
    let pad = pad_sign * pad_world;
    let world_pos = tile_rect.rect.xy + vertex.quad_pos * tile_rect.rect.zw + pad;
    out.clip_position = world_to_ndc(world_pos);
    out.uv = vertex.quad_pos + pad / tile_rect.rect.zw;

    return out;
}

// The mip level one sharper than the footprint alone picks: minified terrain keeps its detail.
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    return textureSampleGrad(tile_texture, tile_sampler, in.uv, dpdx(in.uv) * 0.5, dpdy(in.uv) * 0.5);
}
