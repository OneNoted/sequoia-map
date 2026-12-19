struct Viewport {
    offset: vec2<f32>,
    scale: f32,
    time: f32,
    resolution: vec2<f32>,
    cooldown: vec2<f32>,
    interaction: vec4<i32>,
    territory: vec2<f32>,
    dpr: f32,
    y_flip: f32,
};

@group(0) @binding(0)
var<uniform> vp: Viewport;

fn screen_to_ndc(screen: vec2<f32>) -> vec4<f32> {
    let ndc = screen / vp.resolution * 2.0 - 1.0;
    return vec4<f32>(ndc.x, -ndc.y * vp.y_flip, 0.0, 1.0);
}

fn world_to_ndc(world: vec2<f32>) -> vec4<f32> {
    return screen_to_ndc(world * vp.scale + vp.offset);
}
