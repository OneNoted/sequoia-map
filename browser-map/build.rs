use std::fmt::Write;
use std::path::PathBuf;
use std::{env, fs};

use naga::back::glsl;
use naga::valid::{Capabilities, ValidationFlags, Validator};

fn main() {
    let dir = PathBuf::from("src/gpu");
    println!("cargo:rerun-if-changed=src/gpu");
    let viewport = fs::read_to_string(dir.join("viewport.wgsl")).unwrap();
    let mut shaders = String::new();
    for name in [
        "connection",
        "glow",
        "icon",
        "marker",
        "minimap_blit",
        "overlay",
        "terrain_atlas",
        "territory",
        "text",
        "tile",
        "tile_index",
        "tile_palette",
    ] {
        let mut source = fs::read_to_string(dir.join(format!("{name}.wgsl"))).unwrap();
        if !matches!(name, "minimap_blit" | "tile_index") {
            source.insert_str(0, &viewport);
        }
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        let options = glsl::Options {
            version: glsl::Version::Embedded {
                version: 300,
                is_webgl: true,
            },
            ..Default::default()
        };
        for entry in &module.entry_points {
            let pipeline = glsl::PipelineOptions {
                shader_stage: entry.stage,
                entry_point: entry.name.clone(),
                multiview: None,
            };
            let mut glsl = String::new();
            let reflection = glsl::Writer::new(
                &mut glsl,
                &module,
                &info,
                &options,
                &pipeline,
                Default::default(),
            )
            .unwrap()
            .write()
            .unwrap();
            let binding = |handle: naga::Handle<naga::GlobalVariable>| {
                module.global_variables[handle].binding.as_ref().unwrap()
            };
            let mut blocks: Vec<_> = reflection
                .uniforms
                .into_iter()
                .map(|(handle, block)| (block, binding(handle).group))
                .collect();
            blocks.sort();
            let mut textures: Vec<_> = reflection
                .texture_mapping
                .into_iter()
                .map(|(name, mapping)| (binding(mapping.texture).binding, name))
                .collect();
            textures.sort();
            let samplers: Vec<_> = textures.into_iter().map(|(_, name)| name).collect();
            let id = format!("{name}_{}", entry.name).to_ascii_uppercase();
            writeln!(shaders, "pub const {id}: Shader = Shader {{ name: {id:?}, source: {glsl:?}, blocks: &{blocks:?}, samplers: &{samplers:?} }};").unwrap();
        }
    }
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("shaders.rs"),
        shaders,
    )
    .unwrap();
}
