// The readable font's coverage shaping, appended to `text.wgsl` only for that font, so the
// pixel font's module stays exactly as it was.
//
// The readable font's strokes are only a few atlas texels wide, so the mip levels a map label
// is read from hold them at partial coverage, a half or less once the label is small, which
// `fs_main`'s threshold erases: letters and their halos went faint. Coverage is kept instead,
// with half of it or more drawn solid, so thin strokes stay whole and their edges smooth.
@fragment
fn fs_readable_font(in: VertexOutput) -> @location(0) vec4<f32> {
    let coverage = textureSample(glyph_texture, glyph_sampler, in.uv).a;
    return vec4<f32>(in.color.rgb, smoothstep(0.0, 0.5, coverage) * in.color.a);
}
