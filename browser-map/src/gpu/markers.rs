//! Map Intel markers: the host's [`MapMarkers`] as one instance buffer, drawn over the map
//! at a constant screen size (`marker.wgsl`).

use std::ops::Range;
use std::sync::Arc;

use super::gl::{self, Attribute::*, Buffer, Device, Mesh, Program};
use crate::frame::InitError;
use sequoia_map_engine::map_markers::{MapMarker, MapMarkers, marker_style, shows_node_summaries};
use sequoia_map_engine::viewport::Viewport;

/// Screen margin, CSS pixels, within which a node off screen may still show part of itself.
const NODE_CULL_MARGIN_PX: f64 = 8.0;

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct MarkerInstance {
    world: [f32; 2],
    rgba: [u8; 4],
    shape: u32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct MarkerStyleUniform {
    node: [f32; 4],
    sites: [f32; 4],
    stroke: [f32; 4],
}

pub(super) struct GpuMarkerRenderer {
    program: Program,
    style: Buffer,
    mesh: Mesh,
    uploaded: Option<Arc<MapMarkers>>,
    summaries: Range<u32>,
    sites: Range<u32>,
    /// Instance ranges this frame draws, from `prepare`.
    draw_ranges: Vec<Range<u32>>,
}

impl GpuMarkerRenderer {
    pub fn new(device: &Device) -> Result<Self, InitError> {
        Ok(Self {
            program: Program::new(&device.gl, gl::MARKER_VS_MAIN, gl::MARKER_FS_MAIN)?,
            style: Buffer::uniform(&device.gl, &[0f32; 12])?,
            mesh: device.instances(&[Float(2), Color, Uint])?,
            uploaded: None,
            summaries: 0..0,
            sites: 0..0,
            draw_ranges: Vec::new(),
        })
    }

    /// Uploads a marker set the buffer does not hold yet; returns the bytes uploaded.
    pub(super) fn sync(&mut self, markers: Option<&Arc<MapMarkers>>) -> u64 {
        let unchanged = match (markers, self.uploaded.as_ref()) {
            (Some(next), Some(current)) => Arc::ptr_eq(next, current),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return 0;
        }
        self.uploaded = markers.cloned();
        let Some(markers) = markers else {
            self.summaries = 0..0;
            self.sites = 0..0;
            return 0;
        };

        // Nodes first, so `MapMarkers::node_ranges_in` indexes the buffer directly.
        let instances: Vec<MarkerInstance> = markers
            .nodes()
            .iter()
            .chain(markers.summaries())
            .chain(markers.sites())
            .map(instance)
            .collect();
        let nodes_end = markers.nodes().len() as u32;
        let summaries_end = nodes_end + markers.summaries().len() as u32;
        self.summaries = nodes_end..summaries_end;
        self.sites = summaries_end..instances.len() as u32;
        self.mesh.upload(&instances)
    }

    /// Picks this frame's markers (summaries when zoomed out, else the nodes of the cells in
    /// view, then the sites over them) and writes their sizes, before the render pass.
    /// Returns false when nothing shows.
    pub(super) fn prepare(&mut self, vp: &Viewport, css_size: (f64, f64), dpr: f32) -> bool {
        self.draw_ranges.clear();
        let Some(markers) = self.uploaded.as_ref() else {
            return false;
        };
        if shows_node_summaries(vp.scale) {
            self.draw_ranges.push(self.summaries.clone());
        } else {
            let margin = NODE_CULL_MARGIN_PX;
            let (min_x, min_z) = vp.screen_to_world(-margin, -margin);
            let (max_x, max_z) = vp.screen_to_world(css_size.0 + margin, css_size.1 + margin);
            self.draw_ranges.extend(
                markers.node_ranges_in([min_x as f32, min_z as f32], [max_x as f32, max_z as f32]),
            );
        }
        self.draw_ranges.push(self.sites.clone());
        self.draw_ranges.retain(|range| !range.is_empty());
        if self.draw_ranges.is_empty() {
            return false;
        }
        let style = marker_style(vp.scale);
        let uniform = MarkerStyleUniform {
            node: [
                style.node_radius,
                style.simple_node_size,
                style.summary_size,
                1.0 / dpr,
            ],
            sites: [
                style.event_radius,
                style.raid_radius,
                style.camp_radius,
                style.site_stroke_width,
            ],
            stroke: style.site_stroke_rgba,
        };

        self.style.write(&uniform);
        true
    }

    pub fn draw(&self) -> u32 {
        self.program.bind();
        self.style.bind(1);
        self.mesh.draw_ranges(&self.draw_ranges);
        self.draw_ranges.len() as u32
    }
}

fn instance(marker: &MapMarker) -> MarkerInstance {
    let [r, g, b] = marker.rgb;
    MarkerInstance {
        world: marker.world,
        rgba: [r, g, b, 255],
        shape: marker.shape.code(),
    }
}
