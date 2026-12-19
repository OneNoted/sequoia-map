//! The [WebGL2](https://registry.khronos.org/webgl/specs/latest/2.0/) map renderer.
//!
//! It owns every GPU resource: pipelines, tile textures, the glyph and icon atlases, the
//! cached instance buffers and the minimap terrain image. What to rebuild each frame is
//! decided by the scene planner and passed in as a [`Rebuild`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use sequoia_map_engine::claim_labels::{
    self, CLAIM_LABEL_LETTER_SPACING_EM, ClaimCluster, build_claim_clusters,
    claim_label_zoom_active, select_claim_label_candidates,
};
use sequoia_map_engine::colors::brighten;
use sequoia_map_engine::connections::{ConnectionMesh, ConnectionProjection, ConnectionVertex};
use sequoia_map_engine::cooldown::{COOLDOWN_SECS, CooldownEndsCache};
use sequoia_map_engine::defense::DefenseTier;
use sequoia_map_engine::hq_layout::{Caption, HqCrown, HqLayout, TerritoryBox};
use sequoia_map_engine::icon_atlas::ICON_COUNT;
use sequoia_map_engine::label_layout::{
    COOLDOWN_RGB, IconKind, abbreviate_name, compute_label_layout_metrics,
    dynamic_label_next_update_age, dynamic_text_state, resource_icon_sequence,
    resource_icons_drawable, write_age, write_age_compound,
};
use sequoia_map_engine::minimap::MinimapLayout;
use sequoia_map_engine::overlay_sizing::{
    DynamicLabelSizing, STATIC_NAME_BASELINE_GAP_MULTIPLIER, STATIC_NAME_MIN_RENDERED_PX,
    compute_dynamic_label_sizing, compute_far_zoom_tag_sizing,
    compute_overflowing_resource_icon_center_y_world, compute_resource_icon_center_y_world,
    compute_resource_icon_label_lift_world, compute_resource_icon_size_world,
    compute_static_label_sizing, compute_territory_ornament_sizing,
    compute_territory_ornament_tint, dynamic_label_sizing, static_name_bottom_bound,
};
use sequoia_map_engine::scene::{
    LABEL_VISIBILITY_MIN_SCALE, NextRefresh, Rebuild, TIMER_VISIBILITY_MIN_SCALE,
};
use sequoia_map_engine::settings::{
    GUILD_FILL_ALPHA, NameColor, RenderSettings, WarOutlineColor, WarOutlineStyle,
};
use sequoia_map_engine::territory::{ClientTerritory, ClientTerritoryMap, is_sequoia_guild};
use sequoia_map_engine::time_format::write_hms;
use sequoia_map_engine::viewport::{Viewport, WorldRect};
use sequoia_shared::TreasuryLevel;
use sequoia_shared::colors::hsl_to_rgb;
use sequoia_shared::territory::Resources;
use sequoia_shared::war_board::StageKind;

use crate::frame::{Frame, FrameMetrics, FrameOutcome, InitError, InitStage};
use crate::highlight::InstanceIndex;
use crate::icons::ResourceAtlas;

mod gl;
mod glyphs;
mod markers;
mod overlay;
mod terrain;
use gl::{Attribute::Float, Buffer, Device, Gl, Mesh, Program, Texture};
use glyphs::{GlyphMeta, GlyphRef, GlyphSet, TextFit, hq_caption, line_units_with_tracking};
use markers::GpuMarkerRenderer;
use overlay::GpuOverlayRenderer;

const STATIC_NAME_FILL_ALPHA_MULTIPLIER: f32 = 0.84;
const STATIC_NAME_HALO_ALPHA_MULTIPLIER: f32 = 0.88;

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct ViewportUniform {
    offset: [f32; 2],
    scale: f32,
    time: f32,
    resolution: [f32; 2],
    /// The timer clock relative to init, and [`COOLDOWN_FILL`] and [`COOLDOWN_PULSE`]. Only
    /// the territory shader reads it; the others leave the slot as padding.
    cooldown: [f32; 2],
    /// The hovered and selected territories' instance indices, or [`NO_INSTANCE`]; only the
    /// territory shader reads them. Kept here rather than in the instances, so a change of
    /// hover or selection rewrites this uniform instead of every territory instance.
    interaction: [i32; 4],
    /// How the territory opacity fades or firms the resting fill and border (see
    /// `RenderSettings::territory_fill`). Only the territory shader reads it.
    territory: [f32; 2],
    /// Device pixels per CSS pixel: the text shader starts glyphs on whole device pixels.
    dpr: f32,
    /// [`CANVAS_Y_FLIP`] when drawing into the canvas, [`TEXTURE_Y_FLIP`] into a texture.
    y_flip: f32,
}

const CANVAS_Y_FLIP: f32 = -1.0;
const TEXTURE_Y_FLIP: f32 = 1.0;
/// The territory overlay as it has always been drawn: the minimap's overview, and the default.
const FULL_TERRITORY: [f32; 2] = [1.0, 0.0];

/// Cooling territories show the fill instead of the bar.
const COOLDOWN_FILL: u32 = 1;
/// A cooling fill pulses over its final seconds.
const COOLDOWN_PULSE: u32 = 2;

/// Per-territory instance data: 28 floats = 112 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct TerritoryInstance {
    rect: [f32; 4],          // x, y, width, height (world coords)
    color: [f32; 4],         // r, g, b, 1.0 — target/static guild color
    state: [f32; 4],         // fill_alpha, border_alpha, flags, 0.0
    cooldown: [f32; 4],      // acquired_time_rel_secs, war start, queue start, queue end
    anim_color: [f32; 4],    // from_r, from_g, from_b, 0.0
    anim_time: [f32; 4],     // start_time_relative_secs, duration_secs, war outline width, opacity
    resource_data: [f32; 4], // mode, idx_a, idx_b, flags
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct GlowUniform {
    rect: [f32; 4],
    glow_color: [f32; 4],
    expand: f32,
    falloff: f32,
    ring_width: f32,
    fill_tint_alpha: f32,
    fill_tint_rgb: [f32; 3],
    _pad: f32,
}

/// One glyph of a label, drawn twice: in its halo colour from the halo atlas, then, after
/// every halo of its layer, in its fill colour from the fill atlas.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct TextInstance {
    rect: [f32; 4],    // world x, y, w, h
    uv_rect: [f32; 4], // u0, v0, u1, v1
    fill: [f32; 4],    // rgba
    halo: [f32; 4],    // rgba
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct IconInstance {
    rect: [f32; 4],    // world x, y, w, h
    uv_rect: [f32; 4], // u0, v0, u1, v1
    tint: [f32; 4],    // rgba
}

/// `connection.wgsl`'s per-frame projection of the camera-independent connection mesh.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct ConnectionProjectionUniform {
    world_per_px: f32,
    fade: f32,
    _pad: [f32; 2],
}

impl ConnectionProjectionUniform {
    /// For vertices that are not connections (minimap background and frame): no spread, no
    /// fade.
    const NEUTRAL: Self = Self {
        world_per_px: 0.0,
        fade: 1.0,
        _pad: [0.0; 2],
    };
}

struct GlyphAtlas {
    masks: [(Program, Texture); 2],
    glyphs: GlyphSet,
    line_height: f32,
    readable: bool,
    pending: Option<String>,
}

struct GpuIconRenderer {
    texture: Texture,
    mesh: Mesh,
    instances_buf: Vec<IconInstance>,
    uv_by_kind: HashMap<IconKind, [f32; 4]>,
    default_ornament_uv: [f32; 4],
    default_ornament_aspect: f32,
    sequoia_ornament_uv: [f32; 4],
    sequoia_ornament_aspect: f32,
}

const GLYPH_ATLAS_FONT_PX: f64 = 96.0;
const GLYPH_ATLAS_PADDING_PX: f64 = 6.0;
const GLYPH_ATLAS_STROKE_FACTOR: f64 = 0.094;
const GLYPH_ATLAS_STROKE_MIN_PX: f64 = 1.6;
const GLYPH_ATLAS_BLEED_FACTOR: f32 = 0.62;
const GLYPH_ATLAS_BLEED_EXTRA_PX: f32 = 1.1;
const GLYPH_ATLAS_CHARS: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789 [](){}<>+-=_,.:;!?'/\\\\|@#$%^&*~`\\\"…";
const GLYPH_ATLAS_COLS: usize = 16;
const STATIC_TAG_LETTER_SPACING_EM: f32 = 0.07;
const STATIC_NAME_LETTER_SPACING_EM: f32 = 0.057;
const STATIC_TAG_MIN_WIDTH_WORLD: f32 = 88.0;
const STATIC_NAME_MIN_WIDTH_WORLD: f32 = 176.0;
const STATIC_TAG_MIN_RENDERED_PX: f32 = 13.5;
const DYNAMIC_TIME_LETTER_SPACING_EM: f32 = 0.035;
const DYNAMIC_TIME_MIN_RENDERED_PX: f32 = 11.5;
const DYNAMIC_COOLDOWN_MIN_RENDERED_PX: f32 = 12.0;
/// Territory instance flags for the war stages; `territory.wgsl` reads the same bits.
const WAR_FLAG_FIGHTING: u32 = 8;
const WAR_FLAG_ENTERED: u32 = 16;
const WAR_FLAG_QUEUED: u32 = 32;
/// The war outline settings, per instance; see `territory.wgsl`.
const WAR_FLAG_SOLID: u32 = 64;
/// Set only when the expected start is known.
const WAR_FLAG_URGENCY: u32 = 128;
/// Set only on a queued territory whose queue timer is known.
const WAR_FLAG_PROGRESS: u32 = 256;
/// Smallest far-zoom guild name an HQ shows before falling back to its tag, screen pixels.
const FAR_ZOOM_CAPTION_MIN_PX: f32 = 8.0;
const ORNAMENT_MIN_RENDERED_PX: f32 = 1.0;
const ORNAMENT_UV_PADDING_PX: u32 = 2;
const SEQUOIA_ORNAMENT_FALLBACK_GOLD: [u8; 3] = [245, 197, 66];

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

/// Whether a territory `sw` x `sh` CSS pixels on screen draws its resource icons: when they
/// are on and it has some, and it is large enough for them unless the viewer keeps icons that
/// do not fit.
#[inline]
fn resource_icons_visible_for_territory(
    settings: &RenderSettings,
    sw: f32,
    sh: f32,
    detail_layout_alpha: f32,
    resources: &Resources,
) -> bool {
    settings.show_resource_icons
        && resource_icons_drawable(resources)
        && (settings.show_overflowing_tags_and_icons
            || (sw > 55.0 && sh > 35.0 && detail_layout_alpha > 0.001))
}

#[inline]
/// Whether the territory reaches into `area`.
fn in_area(area: &WorldRect, ct: &ClientTerritory) -> bool {
    let loc = &ct.territory.location;
    area.overlaps(&WorldRect {
        left: f64::from(loc.left()),
        top: f64::from(loc.top()),
        right: f64::from(loc.right()),
        bottom: f64::from(loc.bottom()),
    })
}

struct TimerLayout {
    time_y: Option<f32>,
    cooldown_y: Option<f32>,
    bottom: f32,
}

fn timer_layout(
    ct: &ClientTerritory,
    settings: &RenderSettings,
    scale: f64,
    sizing: DynamicLabelSizing,
    fresh: bool,
    detail_layout_alpha: f32,
    resource_icons_visible: bool,
) -> TimerLayout {
    let loc = &ct.territory.location;
    let ww = loc.width() as f32;
    let hh = loc.height() as f32;
    let cy = loc.midpoint_y() as f32;
    let px_per_world = scale as f32;
    let DynamicLabelSizing {
        tag_size,
        detail_size,
        time_size,
        cooldown_size,
        line_gap,
        ..
    } = sizing;
    let visible = scale >= TIMER_VISIBILITY_MIN_SCALE;
    let countdown = visible
        && settings.show_countdown
        && fresh
        && cooldown_size * px_per_world >= DYNAMIC_COOLDOWN_MIN_RENDERED_PX;
    let elapsed = visible
        && !countdown
        && (settings.show_countdown || settings.granular_map_time || settings.compound_map_time)
        && time_size * px_per_world >= DYNAMIC_TIME_MIN_RENDERED_PX;
    let lift =
        compute_resource_icon_label_lift_world(hh, detail_layout_alpha, resource_icons_visible);
    let mut name_bottom = static_name_bottom_bound(
        true,
        settings.show_names,
        ww,
        hh,
        cy,
        px_per_world,
        settings.label_scales.static_tag(),
        settings.label_scales.static_name(),
        resource_icons_visible,
    );
    if headquarters(ct)
        && let Some(bottom) =
            hq_static_label_bottom(ct, settings, HqCrown::from_settings(settings), px_per_world)
    {
        name_bottom = Some(name_bottom.map_or(bottom, |y| y.max(bottom)));
    }
    let compact = cy + tag_size * 0.5 - lift;
    let mut time_y = compact + detail_size * 0.5 + line_gap;
    if let Some(y) = name_bottom {
        time_y = time_y.max(y + time_size * 0.5 + line_gap * 0.8);
    }
    let mut bottom = if elapsed || countdown {
        lerp_f32(compact, time_y + time_size * 0.5, detail_layout_alpha)
    } else {
        compact
    };
    if let Some(y) = name_bottom {
        bottom = bottom.max(y + line_gap * 0.6);
    }
    TimerLayout {
        time_y: elapsed.then_some(time_y),
        cooldown_y: countdown.then_some(bottom + cooldown_size * 0.5 + 3.5 + line_gap * 0.35),
        bottom,
    }
}

fn headquarters(ct: &ClientTerritory) -> bool {
    ct.territory
        .runtime
        .as_ref()
        .and_then(|r| r.headquarters)
        .unwrap_or_default()
}

fn hq_label_max_width_world(territory_width: f32, padding_world: f32) -> f32 {
    (territory_width - padding_world).max(1.0)
}

/// Whether territory tags use the far-zoom sizing at this zoom.
fn far_zoom_tags_active(settings: &RenderSettings, px_per_world: f32) -> bool {
    !settings.show_claim_labels
        && settings.show_far_zoom_territory_tags
        && claim_label_zoom_active(f64::from(px_per_world))
}

/// A territory's caption, the line naming its owner, as the static label pass lays it out at
/// this zoom: the far-zoom tag when zoomed out with tags on, the static tag otherwise, nothing
/// under claim labels. An HQ's crown is sized from it and makes room for it if drawn.
fn caption_metrics(ct: &ClientTerritory, settings: &RenderSettings, px_per_world: f32) -> Caption {
    let loc = &ct.territory.location;
    let (ww, hh) = (loc.width() as f32, loc.height() as f32);
    let (sw, sh) = (ww * px_per_world, hh * px_per_world);
    let cy = loc.midpoint_y() as f32;
    let icon_alpha =
        compute_label_layout_metrics(f64::from(sw), f64::from(sh), false).detail_layout_alpha;
    let icons_visible =
        resource_icons_visible_for_territory(settings, sw, sh, icon_alpha, &ct.territory.resources);
    let static_sizing = compute_static_label_sizing(ww, hh);
    let static_tag_size = static_sizing.as_ref().map_or(0.0, |sizing| {
        sizing.tag_size * settings.label_scales.static_tag()
    });
    let claims_zoom = claim_label_zoom_active(f64::from(px_per_world));
    if settings.show_claim_labels && claims_zoom {
        return Caption {
            size: static_tag_size,
            center_y: cy,
            drawn: false,
        };
    }
    if far_zoom_tags_active(settings, px_per_world) {
        let sizing = compute_far_zoom_tag_sizing(
            sw,
            sh,
            px_per_world,
            settings.label_scales.static_tag(),
            settings.show_overflowing_tags_and_icons,
        );
        let lift = compute_resource_icon_label_lift_world(hh, icon_alpha, icons_visible);
        let has_tag =
            !ct.territory.guild.is_unclaimed() && !ct.territory.guild.prefix.trim().is_empty();
        return Caption {
            size: sizing
                .as_ref()
                .map_or(static_tag_size, |sizing| sizing.font_height_world),
            center_y: cy - lift,
            drawn: sizing.is_some() && has_tag,
        };
    }
    let Some(sizing) = static_sizing else {
        return Caption {
            size: 0.0,
            center_y: cy,
            drawn: false,
        };
    };
    let detail_size = sizing.detail_size * settings.label_scales.static_name();
    let lift =
        compute_resource_icon_label_lift_world(hh, sizing.detail_layout_alpha, icons_visible);
    Caption {
        size: static_tag_size,
        center_y: lerp_f32(
            cy,
            cy - (detail_size + 1.0) * 0.45,
            sizing.detail_layout_alpha,
        ) - lift,
        drawn: static_tag_size * px_per_world >= STATIC_TAG_MIN_RENDERED_PX,
    }
}

/// The HQ crown and the caption under it, laid out for this zoom, with the caption.
fn hq_layout(
    ct: &ClientTerritory,
    settings: &RenderSettings,
    hq: HqCrown,
    px_per_world: f32,
) -> (HqLayout, Caption) {
    let caption = caption_metrics(ct, settings, px_per_world);
    let loc = &ct.territory.location;
    let territory = TerritoryBox {
        top: loc.top() as f32,
        width: loc.width() as f32,
        height: loc.height() as f32,
    };
    (hq.layout(territory, px_per_world, caption), caption)
}

/// Use the same footprint for the drawn icon and for claim label clearance.
fn crown_slot(
    ct: &ClientTerritory,
    settings: &RenderSettings,
    hq: HqCrown,
    scale: f32,
) -> Option<(f32, f32)> {
    if hq.fills(scale) {
        let loc = &ct.territory.location;
        let short_side = loc.width().min(loc.height()).max(1) as f32;
        Some((hq.fill_size(short_side, scale), loc.midpoint_y() as f32))
    } else {
        hq_layout(ct, settings, hq, scale)
            .0
            .crown
            .map(|slot| (slot.size, slot.center_y))
    }
}

/// Bottom of an HQ territory's static labels (caption, then territory name), so the timers
/// and resource icons below start clear of them.
fn hq_static_label_bottom(
    ct: &ClientTerritory,
    settings: &RenderSettings,
    hq: HqCrown,
    px_per_world: f32,
) -> Option<f32> {
    let loc = &ct.territory.location;
    let sizing = compute_static_label_sizing(loc.width() as f32, loc.height() as f32)?;
    let (layout, caption) = hq_layout(ct, settings, hq, px_per_world);
    let caption_size = caption.size;
    let detail_size = sizing.detail_size * settings.label_scales.static_name();
    let caption_visible = caption.drawn;
    let name_visible = settings.show_names
        && sizing.detail_layout_alpha > 0.02
        && detail_size * px_per_world >= STATIC_NAME_MIN_RENDERED_PX;
    let mut bottom = caption_visible.then_some(layout.caption_y + caption_size * 0.5);
    if name_visible {
        let name_y = layout.caption_y
            + caption_size * 0.5
            + detail_size * STATIC_NAME_BASELINE_GAP_MULTIPLIER;
        let name_bottom = name_y + detail_size * 0.5;
        bottom = Some(bottom.map_or(name_bottom, |bottom| bottom.max(name_bottom)));
    }
    bottom
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge0 >= edge1 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ornament_mask_alpha(r: u8, g: u8, b: u8, src_a: u8) -> u8 {
    let lum = u16::from(r.max(g).max(b));
    ((lum * u16::from(src_a) + 127) / 255) as u8
}

#[inline]
fn is_sequoia_ornament_gold_sample(r: u8, g: u8, b: u8, alpha: u8) -> bool {
    if alpha <= 24 {
        return false;
    }
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let spread = maxc - minc;
    r >= 110 && g >= 80 && r > g && g > b.saturating_add(6) && spread >= 20
}

#[inline]
fn is_sequoia_ornament_neutral_highlight(r: u8, g: u8, b: u8, alpha: u8) -> bool {
    if alpha <= 24 {
        return false;
    }
    let maxc = r.max(g).max(b);
    let minc = r.min(g).min(b);
    let spread = maxc - minc;
    maxc >= 150 && spread <= 36
}

fn derive_sequoia_ornament_gold(
    pixels: &[u8],
    atlas_w: u32,
    slot_x: u32,
    slot_w: u32,
    slot_h: u32,
) -> [u8; 3] {
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut weight_total = 0u64;

    for y in 0..slot_h {
        for x in 0..slot_w {
            let atlas_px_x = slot_x + x;
            let idx = ((y * atlas_w + atlas_px_x) * 4) as usize;
            let r = pixels[idx];
            let g = pixels[idx + 1];
            let b = pixels[idx + 2];
            let src_a = pixels[idx + 3];
            let alpha = ornament_mask_alpha(r, g, b, src_a);
            if !is_sequoia_ornament_gold_sample(r, g, b, alpha) {
                continue;
            }
            let weight = u64::from(alpha) * u64::from(r.max(g).max(b));
            sum_r += u64::from(r) * weight;
            sum_g += u64::from(g) * weight;
            sum_b += u64::from(b) * weight;
            weight_total += weight;
        }
    }

    if weight_total == 0 {
        return SEQUOIA_ORNAMENT_FALLBACK_GOLD;
    }

    [
        (sum_r / weight_total) as u8,
        (sum_g / weight_total) as u8,
        (sum_b / weight_total) as u8,
    ]
}

fn name_color_rgba(name_color: NameColor, guild_rgb: (u8, u8, u8)) -> [f32; 4] {
    match name_color {
        NameColor::White => [220.0 / 255.0, 218.0 / 255.0, 210.0 / 255.0, 0.95],
        NameColor::Guild => {
            let (r, g, b) = brighten(guild_rgb.0, guild_rgb.1, guild_rgb.2, 1.6);
            [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 0.95]
        }
        NameColor::Gold => [245.0 / 255.0, 197.0 / 255.0, 66.0 / 255.0, 0.95],
        NameColor::Copper => [181.0 / 255.0, 103.0 / 255.0, 39.0 / 255.0, 0.95],
        NameColor::Muted => [120.0 / 255.0, 116.0 / 255.0, 112.0 / 255.0, 0.86],
    }
}

/// The CSS font the glyph atlas is drawn and measured in.
fn glyph_atlas_font(readable_font: bool) -> String {
    if readable_font {
        format!("{GLYPH_ATLAS_FONT_PX}px 'Inter', system-ui, sans-serif")
    } else {
        format!("{GLYPH_ATLAS_FONT_PX}px 'SilkscreenLocal', monospace")
    }
}

/// Whether `font`'s faces have loaded; true where the browser cannot tell.
fn font_loaded(font: &str) -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.fonts().check(font).ok())
        .unwrap_or(true)
}

fn atlas_canvas() -> Option<(HtmlCanvasElement, CanvasRenderingContext2d)> {
    let canvas = web_sys::window()?
        .document()?
        .create_element("canvas")
        .ok()?
        .dyn_into::<HtmlCanvasElement>()
        .ok()?;
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"willReadFrequently".into(), &true.into());
    let ctx = canvas
        .get_context_with_context_options("2d", &options)
        .ok()??
        .dyn_into()
        .ok()?;
    Some((canvas, ctx))
}

/// `text`, or as much of it as fits before an ellipsis; borrowed when it fits whole.
fn fit_text_to_units_with_tracking<'a>(
    text: &'a str,
    max_units: f32,
    glyphs: &GlyphSet,
    tracking_units: f32,
) -> Cow<'a, str> {
    let tracking_units = tracking_units.max(0.0);
    if max_units <= 0.0 || line_units_with_tracking(text, glyphs, tracking_units) <= max_units {
        return Cow::Borrowed(text);
    }
    let ellipsis = "...";
    let ellipsis_units = line_units_with_tracking(ellipsis, glyphs, tracking_units);
    if ellipsis_units >= max_units {
        return Cow::Borrowed(ellipsis);
    }
    let mut out = String::new();
    let mut used = 0.0f32;
    let mut prev: Option<GlyphRef<'_>> = None;
    for ch in text.chars() {
        let Some(glyph) = glyphs.get(ch) else {
            continue;
        };
        let kern = glyphs.kern(prev, glyph);
        let tracking = if prev.is_some() { tracking_units } else { 0.0 };
        if used + tracking + kern + glyph.meta.advance + ellipsis_units > max_units {
            break;
        }
        used += tracking + kern + glyph.meta.advance;
        out.push(ch);
        prev = Some(glyph);
    }
    if out.is_empty() {
        Cow::Borrowed(ellipsis)
    } else {
        out.push_str(ellipsis);
        Cow::Owned(out)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Low-level glyph emission takes borrowed atlas data, output and per-line geometry/style."
)]
fn push_text_line(
    out: &mut Vec<TextInstance>,
    glyphs: &GlyphSet,
    line_height: f32,
    text: &str,
    cx: f32,
    cy: f32,
    font_height_world: f32,
    max_width_world: f32,
    tracking_units: f32,
    mut fill: [f32; 4],
    mut halo: [f32; 4],
) {
    if text.is_empty() || font_height_world <= 0.0 || max_width_world <= 0.0 || line_height <= 0.0 {
        return;
    }

    let tracking_units = tracking_units.max(0.0);
    let units = line_units_with_tracking(text, glyphs, tracking_units);
    if units <= 0.0 {
        return;
    }
    let mut scale = font_height_world / line_height;
    let width_world = units * scale;
    if width_world > max_width_world {
        scale *= (max_width_world / width_world).clamp(0.2, 1.0);
    }
    let mut cursor_x = cx - (units * scale) / 2.0;
    let line_top_y = cy - font_height_world * 0.5;
    fill[3] = fill[3].clamp(0.0, 1.0);
    halo[3] = halo[3].clamp(0.0, 1.0);
    let mut prev: Option<GlyphRef<'_>> = None;

    for ch in text.chars() {
        let Some(glyph) = glyphs.get(ch) else {
            continue;
        };
        if prev.is_some() {
            cursor_x += tracking_units * scale;
            cursor_x += glyphs.kern(prev, glyph) * scale;
        }
        prev = Some(glyph);
        let glyph = glyph.meta;
        let step_world = glyph.advance * scale;
        let w_world = glyph.draw_width * scale;
        let x_world = cursor_x + glyph.draw_offset_x * scale;
        let h_world = glyph.draw_height * scale;
        let y_world = line_top_y + glyph.draw_offset_y * scale;
        if w_world <= 0.0 {
            cursor_x += step_world;
            continue;
        }
        out.push(TextInstance {
            rect: [x_world, y_world, w_world, h_world],
            uv_rect: glyph.uv_rect,
            fill,
            halo,
        });
        cursor_x += step_world;
    }
}

/// The cached minimap background and tiles, drawn once per layout and tile set.
struct MinimapTerrain {
    layout: MinimapLayout,
    tiles_revision: u64,
    texture: Texture,
}

pub struct GpuRenderer {
    device: Device,
    viewport: Buffer,
    terrain: terrain::Terrain,
    territory: Program,
    territories: Mesh,
    instances_buf: Vec<TerritoryInstance>,
    instance_index: InstanceIndex,
    connection: Program,
    projection: Buffer,
    neutral: Buffer,
    connection_mesh: ConnectionMesh,
    lines: Mesh,
    triangles: Mesh,
    glow: Program,
    glow_params: Buffer,
    minimap: Option<MinimapTerrain>,
    blit: Program,
    minimap_rect: Mesh,
    text: GlyphAtlas,
    font_dirty: bool,
    static_labels: Mesh,
    dynamic_labels: Mesh,
    glyph_instances: Vec<TextInstance>,
    abbreviations: HashMap<String, String>,
    claim_clusters: Option<(u64, Vec<ClaimCluster>)>,
    icon: Program,
    icon_renderer: Option<GpuIconRenderer>,
    markers: GpuMarkerRenderer,
    overlay: GpuOverlayRenderer,
    width: u32,
    height: u32,
    dpr: f32,
    max_anim_end_ms: f64,
    cooldown_ends: CooldownEndsCache,
    start_time_ms: f64,
    last_render_time_ms: f64,
    frame_metrics: FrameMetrics,
}

impl GpuRenderer {
    pub fn init(canvas: HtmlCanvasElement) -> Result<Self, InitError> {
        let device = Device::new(&canvas)?;
        let gl = &device.gl;
        let connections = || Mesh::vertices(gl, &[Float(2), Float(2), Float(2), Float(4)]);
        let renderer = Self {
            viewport: Buffer::uniform(gl, &[0f32; 16])?,
            terrain: terrain::Terrain::new(&device)?,
            territory: Program::new(gl, gl::TERRITORY_VS_MAIN, gl::TERRITORY_FS_MAIN)?,
            territories: device.instances(&[Float(4); 7])?,
            instances_buf: Vec::new(),
            instance_index: InstanceIndex::default(),
            connection: Program::new(gl, gl::CONNECTION_VS_MAIN, gl::CONNECTION_FS_MAIN)?,
            projection: Buffer::uniform(gl, &ConnectionProjectionUniform::NEUTRAL)?,
            neutral: Buffer::uniform(gl, &ConnectionProjectionUniform::NEUTRAL)?,
            connection_mesh: ConnectionMesh::default(),
            lines: connections()?,
            triangles: connections()?,
            glow: Program::new(gl, gl::GLOW_VS_MAIN, gl::GLOW_FS_MAIN)?,
            glow_params: Buffer::uniform(gl, &[0f32; 16])?,
            minimap: None,
            blit: Program::new(gl, gl::MINIMAP_BLIT_VS_MAIN, gl::MINIMAP_BLIT_FS_MAIN)?,
            minimap_rect: connections()?,
            text: Self::build_glyph_atlas(gl, false).ok_or_else(|| {
                InitError::new(InitStage::TextRenderer, "Could not build glyph atlas")
            })?,
            font_dirty: false,
            static_labels: device.instances(&[Float(4); 4])?,
            dynamic_labels: device.instances(&[Float(4); 4])?,
            glyph_instances: Vec::new(),
            abbreviations: HashMap::new(),
            claim_clusters: None,
            icon: Program::new(gl, gl::ICON_VS_MAIN, gl::ICON_FS_MAIN)?,
            icon_renderer: None,
            markers: GpuMarkerRenderer::new(&device)?,
            overlay: GpuOverlayRenderer::new(&device)?,
            width: canvas.width(),
            height: canvas.height(),
            dpr: 1.0,
            max_anim_end_ms: 0.0,
            cooldown_ends: CooldownEndsCache::default(),
            start_time_ms: js_sys::Date::now(),
            last_render_time_ms: 0.0,
            frame_metrics: FrameMetrics::default(),
            device,
        };
        let error = renderer.device.gl.get_error();
        if error != Gl::NO_ERROR {
            return Err(InitError::new(
                InitStage::Resources,
                format!("WebGL error {error:#x}"),
            ));
        }
        Ok(renderer)
    }

    pub fn pending_text_font(&self) -> Option<String> {
        self.text
            .pending
            .clone()
            .or_else(|| self.overlay.pending_font().map(str::to_string))
    }

    pub fn text_font_loaded(&mut self, font: &str) {
        if self.text.pending.as_deref() == Some(font) {
            self.font_dirty = true;
        }
        self.overlay.font_loaded(font);
    }

    fn init_icon_renderer(device: &Device, icons: &ResourceAtlas) -> Option<GpuIconRenderer> {
        let (canvas, ctx) = atlas_canvas()?;
        let resource_atlas_w = icons.resource_image.natural_width().max(1);
        let resource_atlas_h = icons.resource_image.natural_height().max(1);
        let crown_w = icons.hq_crown_image.natural_width().max(1);
        let crown_h = icons.hq_crown_image.natural_height().max(1);
        let ornament_w = icons.territory_ornament_image.natural_width().max(1);
        let ornament_h = icons.territory_ornament_image.natural_height().max(1);
        let sequoia_ornament_w = icons
            .sequoia_territory_ornament_image
            .natural_width()
            .max(1);
        let sequoia_ornament_h = icons
            .sequoia_territory_ornament_image
            .natural_height()
            .max(1);
        let icon_cell_w = (resource_atlas_w / ICON_COUNT).max(1);
        let icon_cell_h = resource_atlas_h.max(1);
        let crown_slot_w = icon_cell_w.max(crown_w);
        let crown_slot_h = crown_h;
        let resource_x = 0u32;
        let crown_x = resource_x + resource_atlas_w;
        let ornament_x = crown_x + crown_slot_w;
        let sequoia_ornament_x = ornament_x + ornament_w;
        let atlas_w = sequoia_ornament_x + sequoia_ornament_w;
        let atlas_h = icon_cell_h
            .max(crown_h)
            .max(ornament_h)
            .max(sequoia_ornament_h);
        canvas.set_width(atlas_w);
        canvas.set_height(atlas_h);
        ctx.clear_rect(0.0, 0.0, atlas_w as f64, atlas_h as f64);
        ctx.set_image_smoothing_enabled(false);
        ctx.draw_image_with_html_image_element_and_dw_and_dh(
            &icons.resource_image,
            resource_x as f64,
            0.0,
            resource_atlas_w as f64,
            icon_cell_h as f64,
        )
        .ok()?;
        ctx.draw_image_with_html_image_element_and_dw_and_dh(
            &icons.hq_crown_image,
            crown_x as f64,
            0.0,
            crown_slot_w as f64,
            crown_slot_h as f64,
        )
        .ok()?;
        ctx.draw_image_with_html_image_element(
            &icons.territory_ornament_image,
            ornament_x as f64,
            0.0,
        )
        .ok()?;
        ctx.draw_image_with_html_image_element(
            &icons.sequoia_territory_ornament_image,
            sequoia_ornament_x as f64,
            0.0,
        )
        .ok()?;
        ctx.set_image_smoothing_enabled(true);

        let image_data = ctx
            .get_image_data(0.0, 0.0, atlas_w as f64, atlas_h as f64)
            .ok()?;
        let mut pixels = image_data.data().0;

        let atlas_wf = atlas_w as f32;
        let atlas_hf = atlas_h as f32;
        let sequoia_target_gold = derive_sequoia_ornament_gold(
            &pixels,
            atlas_w,
            sequoia_ornament_x,
            sequoia_ornament_w,
            sequoia_ornament_h,
        );
        #[derive(Clone, Copy)]
        enum OrnamentColorMode {
            MonochromeMask,
            MatchSequoiaBorderGold,
        }
        let mut extract_ornament =
            |slot_x: u32, slot_w: u32, slot_h: u32, color_mode: OrnamentColorMode| {
                let mut orn_min_x = slot_w;
                let mut orn_min_y = slot_h;
                let mut orn_max_x = 0u32;
                let mut orn_max_y = 0u32;
                let mut orn_found = false;
                for y in 0..slot_h {
                    for x in 0..slot_w {
                        let atlas_px_x = slot_x + x;
                        let idx = ((y * atlas_w + atlas_px_x) * 4) as usize;
                        let r = pixels[idx];
                        let g = pixels[idx + 1];
                        let b = pixels[idx + 2];
                        let src_a = pixels[idx + 3];
                        let alpha = ornament_mask_alpha(r, g, b, src_a);
                        match color_mode {
                            OrnamentColorMode::MonochromeMask => {
                                pixels[idx] = 255;
                                pixels[idx + 1] = 255;
                                pixels[idx + 2] = 255;
                                pixels[idx + 3] = alpha;
                            }
                            OrnamentColorMode::MatchSequoiaBorderGold => {
                                if is_sequoia_ornament_neutral_highlight(r, g, b, alpha) {
                                    pixels[idx] = sequoia_target_gold[0];
                                    pixels[idx + 1] = sequoia_target_gold[1];
                                    pixels[idx + 2] = sequoia_target_gold[2];
                                }
                                pixels[idx + 3] = alpha;
                            }
                        }
                        if alpha > 6 {
                            orn_found = true;
                            orn_min_x = orn_min_x.min(x);
                            orn_min_y = orn_min_y.min(y);
                            orn_max_x = orn_max_x.max(x);
                            orn_max_y = orn_max_y.max(y);
                        }
                    }
                }
                if orn_found {
                    // Keep the ornament tight enough to hug the corner, but leave a tiny UV
                    // gutter so linear sampling does not chew into the decorative edge.
                    let padded_min_x = orn_min_x.saturating_sub(ORNAMENT_UV_PADDING_PX);
                    let padded_min_y = orn_min_y.saturating_sub(ORNAMENT_UV_PADDING_PX);
                    let padded_max_x = orn_max_x
                        .saturating_add(ORNAMENT_UV_PADDING_PX)
                        .min(slot_w.saturating_sub(1));
                    let padded_max_y = orn_max_y
                        .saturating_add(ORNAMENT_UV_PADDING_PX)
                        .min(slot_h.saturating_sub(1));
                    let tight_w = (padded_max_x - padded_min_x + 1).max(1);
                    let tight_h = (padded_max_y - padded_min_y + 1).max(1);
                    (
                        [
                            ((slot_x + padded_min_x) as f32) / atlas_wf,
                            (padded_min_y as f32) / atlas_hf,
                            ((slot_x + padded_max_x + 1) as f32) / atlas_wf,
                            ((padded_max_y + 1) as f32) / atlas_hf,
                        ],
                        (tight_w as f32 / tight_h as f32).clamp(0.2, 5.0),
                    )
                } else {
                    (
                        [
                            (slot_x as f32) / atlas_wf,
                            0.0,
                            ((slot_x + slot_w) as f32) / atlas_wf,
                            (slot_h as f32) / atlas_hf,
                        ],
                        (slot_w as f32 / slot_h as f32).clamp(0.2, 5.0),
                    )
                }
            };
        let (default_ornament_uv, default_ornament_aspect) = extract_ornament(
            ornament_x,
            ornament_w,
            ornament_h,
            OrnamentColorMode::MonochromeMask,
        );
        let (sequoia_ornament_uv, sequoia_ornament_aspect) = extract_ornament(
            sequoia_ornament_x,
            sequoia_ornament_w,
            sequoia_ornament_h,
            OrnamentColorMode::MatchSequoiaBorderGold,
        );
        let icon_v1 = (icon_cell_h as f32 / atlas_hf).clamp(0.0, 1.0);
        let mut uv_by_kind = HashMap::with_capacity((ICON_COUNT + 1) as usize);
        let resource_icon_uv = |index: u32| {
            let x0 = resource_x + index * icon_cell_w;
            let x1 = (resource_x + (index + 1) * icon_cell_w).min(resource_x + resource_atlas_w);
            [(x0 as f32) / atlas_wf, 0.0, (x1 as f32) / atlas_wf, icon_v1]
        };
        uv_by_kind.insert(IconKind::Emerald, resource_icon_uv(0));
        uv_by_kind.insert(IconKind::Ore, resource_icon_uv(1));
        uv_by_kind.insert(IconKind::Crops, resource_icon_uv(2));
        uv_by_kind.insert(IconKind::Fish, resource_icon_uv(3));
        uv_by_kind.insert(IconKind::Wood, resource_icon_uv(4));
        uv_by_kind.insert(IconKind::Rainbow, resource_icon_uv(5));
        uv_by_kind.insert(
            IconKind::HqCrown,
            [
                (crown_x as f32) / atlas_wf,
                0.0,
                ((crown_x + crown_slot_w) as f32) / atlas_wf,
                (crown_slot_h as f32) / atlas_hf,
            ],
        );

        let texture = Texture::new(&device.gl, (atlas_w, atlas_h), Gl::RGBA8, 1)?;
        texture.write((0, 0), (atlas_w, atlas_h), Gl::RGBA, &pixels)?;
        Some(GpuIconRenderer {
            texture,
            mesh: device.instances(&[Float(4); 3]).ok()?,
            instances_buf: Vec::new(),
            uv_by_kind,
            default_ornament_uv,
            default_ornament_aspect,
            sequoia_ornament_uv,
            sequoia_ornament_aspect,
        })
    }

    /// Draws the glyphs on a 2D canvas, twice (fills, then halo strokes), and uploads each
    /// drawing straight from the canvas, with mip levels drawn on the GPU: no pixels pass
    /// through WebAssembly memory, which would keep the largest copy's size for good.
    fn build_glyph_atlas(gl: &Gl, readable: bool) -> Option<GlyphAtlas> {
        let (canvas, ctx) = atlas_canvas()?;
        let chars: Vec<char> = GLYPH_ATLAS_CHARS.chars().collect();
        let font = glyph_atlas_font(readable);
        let pending = (!font_loaded(&font)).then(|| font.clone());
        ctx.set_font(&font);
        let mut max_advance = 0.0f64;
        let mut max_left = 0.0f64;
        let mut max_right = 0.0f64;
        let mut max_ascent = 0.0f64;
        let mut max_descent = 0.0f64;
        let mut metrics = Vec::with_capacity(chars.len());
        for ch in &chars {
            let m = ctx.measure_text(&ch.to_string()).ok()?;
            let advance = m.width().max(1.0);
            let left = m.actual_bounding_box_left().max(0.0);
            let right = m.actual_bounding_box_right().max(1.0);
            let ascent = m.actual_bounding_box_ascent().max(1.0);
            let descent = m.actual_bounding_box_descent().max(0.0);
            max_advance = max_advance.max(advance);
            max_left = max_left.max(left);
            max_right = max_right.max(right);
            max_ascent = max_ascent.max(ascent);
            max_descent = max_descent.max(descent);
            metrics.push(
                [advance, left, right.max(advance - left), ascent, descent].map(|v| v as f32),
            );
        }
        let n = chars.len();
        let mut kerning = vec![0.0f32; n * n];
        let mut pair = String::with_capacity(8);
        for (i, &a) in chars.iter().enumerate() {
            for (j, &b) in chars.iter().enumerate() {
                pair.clear();
                pair.push(a);
                pair.push(b);
                let width = ctx.measure_text(&pair).ok()?.width() as f32;
                let kern = width - (metrics[i][0] + metrics[j][0]);
                if kern.abs() > 0.01 {
                    kerning[i * n + j] = kern;
                }
            }
        }
        let line_height_px = (max_ascent + max_descent).max(GLYPH_ATLAS_FONT_PX);
        let stroke_px = ((GLYPH_ATLAS_FONT_PX * GLYPH_ATLAS_STROKE_FACTOR)
            .max(GLYPH_ATLAS_STROKE_MIN_PX)) as f32;
        let ink_bleed_px = stroke_px * GLYPH_ATLAS_BLEED_FACTOR + GLYPH_ATLAS_BLEED_EXTRA_PX;
        let cell_w = (max_advance + max_left + max_right + GLYPH_ATLAS_PADDING_PX * 2.0)
            .ceil()
            .max(GLYPH_ATLAS_FONT_PX * 0.7);
        let cell_h = (line_height_px + GLYPH_ATLAS_PADDING_PX * 2.0).ceil();
        let cols = GLYPH_ATLAS_COLS;
        let rows = chars.len().div_ceil(cols);
        let atlas_w = (cell_w as usize * cols).max(1) as u32;
        let atlas_h = (cell_h as usize * rows).max(1) as u32;
        canvas.set_width(atlas_w);
        canvas.set_height(atlas_h);
        ctx.set_font(&font);
        ctx.set_text_align("left");
        ctx.set_text_baseline("alphabetic");

        let mut metas = Vec::with_capacity(chars.len());
        let atlas_wf = atlas_w as f32;
        let atlas_hf = atlas_h as f32;

        for (i, [raw_advance, left, right, ascent, descent]) in metrics.into_iter().enumerate() {
            let col = (i % cols) as f64;
            let row = (i / cols) as f64;
            let x = col * cell_w;
            let y = row * cell_h;
            let draw_offset_x = -left - ink_bleed_px;
            let draw_width = (left + right + ink_bleed_px * 2.0)
                .max(raw_advance)
                .max(1.0);
            let draw_offset_y = (max_ascent as f32 - ascent) - ink_bleed_px;
            let draw_height = (ascent + descent + ink_bleed_px * 2.0).max(1.0);
            let inset_x = (GLYPH_ATLAS_PADDING_PX * 0.25).max(0.5);
            let inset_y = (GLYPH_ATLAS_PADDING_PX * 0.15).max(0.5);
            let u0_px = (x + GLYPH_ATLAS_PADDING_PX + draw_offset_x as f64)
                .max(x + inset_x)
                .min(x + cell_w - 0.5);
            let u1_px = (x + GLYPH_ATLAS_PADDING_PX + (draw_offset_x + draw_width) as f64)
                .min(x + cell_w - 0.25)
                .max(u0_px + 0.5);
            let v0_px = (y + GLYPH_ATLAS_PADDING_PX + draw_offset_y as f64)
                .max(y + inset_y)
                .min(y + cell_h - 0.5);
            let v1_px = (y + GLYPH_ATLAS_PADDING_PX + (draw_offset_y + draw_height) as f64)
                .min(y + cell_h - 0.25)
                .max(v0_px + 0.5);
            let u0 = (u0_px as f32) / atlas_wf;
            let v0 = (v0_px as f32) / atlas_hf;
            let u1 = (u1_px as f32) / atlas_wf;
            let v1 = (v1_px as f32) / atlas_hf;
            metas.push(GlyphMeta {
                uv_rect: [u0, v0, u1, v1],
                advance: raw_advance,
                draw_offset_x,
                draw_width,
                draw_offset_y,
                draw_height,
            });
        }

        ctx.set_fill_style_str("white");
        ctx.set_stroke_style_str("white");
        ctx.set_line_join("round");
        ctx.set_line_cap("round");
        ctx.set_line_width(stroke_px as f64);
        let mask = |halo| {
            ctx.clear_rect(0.0, 0.0, atlas_w as f64, atlas_h as f64);
            for (i, ch) in chars.iter().enumerate() {
                let x = (i % cols) as f64 * cell_w + GLYPH_ATLAS_PADDING_PX;
                let y = (i / cols) as f64 * cell_h + GLYPH_ATLAS_PADDING_PX + max_ascent;
                if halo {
                    ctx.stroke_text(&ch.to_string(), x, y)
                } else {
                    ctx.fill_text(&ch.to_string(), x, y)
                }
                .ok()?;
            }
            let vs = if halo {
                gl::TEXT_VS_HALO
            } else {
                gl::TEXT_VS_FILL
            };
            let fs = if readable {
                gl::TEXT_FS_READABLE_FONT
            } else {
                gl::TEXT_FS_MAIN
            };
            Some((
                Program::new(gl, vs, fs).ok()?,
                Texture::glyphs(gl, &canvas)?,
            ))
        };
        Some(GlyphAtlas {
            masks: [mask(true)?, mask(false)?],
            glyphs: GlyphSet::new(&chars, metas, kerning),
            line_height: line_height_px as f32,
            readable,
            pending,
        })
    }

    pub fn frame_metrics(&self) -> FrameMetrics {
        self.frame_metrics
    }

    /// The largest surface side the device accepts, in physical pixels.
    pub fn max_surface_side(&self) -> u32 {
        self.device.max_side
    }

    /// Resize the surface when the canvas size changes.
    pub fn resize(&mut self, width: u32, height: u32, dpr: f32) {
        if width == 0 || height == 0 {
            return;
        }
        self.width = width;
        self.height = height;
        self.dpr = dpr;
    }

    /// Build instance data from territories and upload to GPU.
    ///
    /// Animation color interpolation is handled GPU-side: we encode
    /// from_color + timing in the instance data once, and the shader
    /// computes the interpolated color every frame at zero CPU cost.
    fn update_instances(&mut self, frame: &Frame) {
        let settings = frame.settings;
        let now = frame.now_ms;
        let start_ms = self.start_time_ms;
        let start_secs = start_ms / 1000.0;

        self.abbreviations
            .retain(|name, _| frame.territories.contains_key(name));
        self.instances_buf.clear();
        self.instances_buf
            .extend(frame.territories.iter().map(|(name, ct)| {
                let loc = &ct.territory.location;
                let (r, g, b) = match frame.heat {
                    Some(heat) => {
                        let take_count = heat.take_counts.get(name).copied().unwrap_or(0);
                        heat.scale.color(take_count)
                    }
                    None => ct.guild_color,
                };

                let resource_data = if settings.defense_highlight {
                    ct.territory
                        .runtime
                        .as_ref()
                        .and_then(|runtime| runtime.defense_tier.as_deref())
                        .map_or([0.0; 4], |tier| DefenseTier::parse(tier).overlay_data())
                } else if settings.resource_highlight {
                    ct.territory.resources.highlight_data()
                } else {
                    [0.0; 4]
                };
                let has_overlay =
                    resource_data[0] > 0.5 || (resource_data[3] as u32 & (1 << 10)) != 0; // mode 0 + double emeralds

                // The shader firms this for the hovered and selected territories.
                let fill_alpha = if has_overlay {
                    settings.overlay_fill_alpha()
                } else {
                    GUILD_FILL_ALPHA
                };

                let is_headquarters = headquarters(ct);
                let mark = frame.war_marks.and_then(|marks| marks.get(name));
                let outline = settings.war_outline.clamped();
                let war_flag = mark.map_or(0, |mark| {
                    let stage = match mark.stage {
                        StageKind::Fighting => WAR_FLAG_FIGHTING,
                        StageKind::Entered => WAR_FLAG_ENTERED,
                        StageKind::Queued => WAR_FLAG_QUEUED,
                    };
                    let solid = outline.style == WarOutlineStyle::Solid;
                    let urgency =
                        outline.color == WarOutlineColor::Urgency && mark.due_at.is_some();
                    let progress = outline.progress && mark.timer.is_some();
                    let flag = |on: bool, bit: u32| if on { bit } else { 0 };
                    stage
                        | flag(solid, WAR_FLAG_SOLID)
                        | flag(urgency, WAR_FLAG_URGENCY)
                        | flag(progress, WAR_FLAG_PROGRESS)
                });
                let relative = |at: i64| (at as f64 - start_secs) as f32;
                let war_times = mark.map_or([0.0; 3], |mark| {
                    let timer = mark.timer.map_or([0.0; 2], |timer| {
                        [relative(timer.queued_at), relative(timer.expires_at)]
                    });
                    [mark.due_at.map_or(0.0, relative), timer[0], timer[1]]
                });
                let flags = (is_headquarters as u32) * 4 + war_flag;

                let acquired_rel_secs = if settings.suppress_cooldown_visuals {
                    -1_000_000.0_f32
                } else {
                    (ct.territory.acquired.timestamp() as f64 - start_secs) as f32
                };

                // Encode animation params for GPU-side interpolation
                let (anim_color, anim_time) = if frame.heat.is_some() {
                    ([0.0; 4], [0.0; 4])
                } else {
                    match ct.animation.as_ref() {
                        Some(anim) if anim.current_color(now).is_some() => {
                            let (fr, fg, fb) =
                                hsl_to_rgb(anim.from_hsl.0, anim.from_hsl.1, anim.from_hsl.2);
                            let rel_start = ((anim.start_time - start_ms) / 1000.0) as f32;
                            let dur_secs = (anim.duration / 1000.0) as f32;
                            (
                                [fr as f32 / 255.0, fg as f32 / 255.0, fb as f32 / 255.0, 0.0],
                                [rel_start, dur_secs, 0.0, 0.0],
                            )
                        }
                        _ => ([0.0; 4], [0.0; 4]),
                    }
                };

                TerritoryInstance {
                    rect: [
                        loc.left() as f32,
                        loc.top() as f32,
                        loc.width() as f32,
                        loc.height() as f32,
                    ],
                    color: [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0],
                    state: [
                        fill_alpha + settings.fill_alpha_boost,
                        0.72,
                        flags as f32,
                        if settings.suppress_cooldown_visuals {
                            1.0
                        } else if settings.thick_cooldown_borders {
                            1.5
                        } else {
                            1.0
                        },
                    ],
                    cooldown: [acquired_rel_secs, war_times[0], war_times[1], war_times[2]],
                    anim_color,
                    anim_time: [anim_time[0], anim_time[1], outline.width, outline.opacity],
                    resource_data,
                }
            }));

        self.instance_index.rebuild(frame.territories.keys());

        // Cache the latest animation end time so render() can check
        // has_anims with a single comparison instead of scanning all territories.
        self.max_anim_end_ms = frame
            .territories
            .values()
            .filter_map(|ct| ct.animation.as_ref())
            .map(|a| a.start_time + a.duration)
            .fold(0.0f64, f64::max);

        self.territories.upload(&self.instances_buf);
    }

    /// Build static text glyph instances (guild tag + optional territory name).
    fn update_static_text_instances(
        &mut self,
        territories: &ClientTerritoryMap,
        territory_revision: u64,
        vp: &Viewport,
        coverage: &WorldRect,
        settings: &RenderSettings,
    ) {
        // Clusters follow the territories only, not the camera: build them once per revision.
        if settings.show_claim_labels
            && claim_label_zoom_active(vp.scale)
            && self
                .claim_clusters
                .as_ref()
                .is_none_or(|(revision, _)| *revision != territory_revision)
        {
            self.claim_clusters = Some((territory_revision, build_claim_clusters(territories)));
        }
        // Label screen rects are in CSS pixels, like the viewport.
        let viewport_screen_bounds = claim_labels::Rect {
            left: 0.0,
            top: 0.0,
            right: self.width as f32 / self.dpr,
            bottom: self.height as f32 / self.dpr,
        };
        let static_tag_scale = settings.label_scales.static_tag();
        let static_name_scale = settings.label_scales.static_name();
        let hq = HqCrown::from_settings(settings);

        let instances = &mut self.glyph_instances;
        instances.clear();
        if vp.scale < LABEL_VISIBILITY_MIN_SCALE {
            self.static_labels.count = 0;
            return;
        }
        let scale = vp.scale as f32;
        {
            let glyphs = &self.text.glyphs;
            let line_height = self.text.line_height;
            let tag_tracking_units = line_height * STATIC_TAG_LETTER_SPACING_EM;
            let name_tracking_units = line_height * STATIC_NAME_LETTER_SPACING_EM;
            let claim_label_zoom = claim_label_zoom_active(vp.scale);
            if settings.show_claim_labels && claim_label_zoom {
                let claim_tracking_units = line_height * CLAIM_LABEL_LETTER_SPACING_EM;
                let claim_clusters = self
                    .claim_clusters
                    .as_ref()
                    .map_or(&[][..], |(_, clusters)| clusters.as_slice());
                let crowns = claim_clusters
                    .iter()
                    .filter_map(|claim| {
                        let ct = territories.get(claim.headquarters.as_ref()?)?;
                        let (size, y) = crown_slot(ct, settings, hq, scale)?;
                        let x = ct.territory.location.midpoint_x() as f32;
                        Some(claim_labels::Rect::from_center_size([x, y], size, size))
                    })
                    .collect::<Vec<_>>();
                let claim_labels = select_claim_label_candidates(
                    claim_clusters,
                    vp,
                    viewport_screen_bounds,
                    &crowns,
                    line_height,
                    |text| line_units_with_tracking(text, glyphs, claim_tracking_units),
                );
                for claim in claim_labels {
                    let (r, g, b) = brighten(
                        claim.guild_color.0,
                        claim.guild_color.1,
                        claim.guild_color.2,
                        1.8,
                    );
                    push_text_line(
                        instances,
                        glyphs,
                        line_height,
                        &claim.text,
                        claim.center_world[0],
                        claim.center_world[1],
                        claim.font_height_world,
                        claim.max_width_world,
                        claim_tracking_units,
                        [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 0.97],
                        [0.0, 0.0, 0.0, 0.84],
                    );
                }
            } else {
                let show_far_zoom_tags = settings.show_far_zoom_territory_tags && claim_label_zoom;
                for (name, ct) in territories.iter().filter(|(_, ct)| in_area(coverage, ct)) {
                    let loc = &ct.territory.location;
                    let ww = loc.width() as f32;
                    let hh = loc.height() as f32;
                    let sw = ww * scale;
                    let sh = hh * scale;
                    let is_hq = headquarters(ct);
                    if is_hq && hq.fills(scale) {
                        continue;
                    }
                    if show_far_zoom_tags {
                        if ct.territory.guild.is_unclaimed() {
                            continue;
                        }
                        if ct.territory.guild.prefix.trim().is_empty() {
                            continue;
                        }
                        let Some(sizing) = compute_far_zoom_tag_sizing(
                            sw,
                            sh,
                            scale,
                            static_tag_scale,
                            settings.show_overflowing_tags_and_icons,
                        ) else {
                            continue;
                        };
                        let hq_placement = is_hq.then(|| hq_layout(ct, settings, hq, scale));
                        let (tag, font_height_world) = match hq_placement {
                            Some(_) => hq_caption(
                                hq,
                                &ct.territory.guild,
                                &TextFit {
                                    glyphs,
                                    line_height,
                                    tracking_units: tag_tracking_units,
                                },
                                sizing.font_height_world,
                                sizing.fit_width_world,
                                FAR_ZOOM_CAPTION_MIN_PX / scale,
                            ),
                            None => (ct.territory.guild.prefix.trim(), sizing.font_height_world),
                        };
                        let units_per_world = line_height / font_height_world.max(0.001);
                        let fitted = fit_text_to_units_with_tracking(
                            tag,
                            sizing.max_width_world * units_per_world,
                            glyphs,
                            tag_tracking_units,
                        );
                        if fitted == "..." {
                            continue;
                        }

                        let resource_icon_detail_layout_alpha =
                            compute_label_layout_metrics(sw as f64, sh as f64, false)
                                .detail_layout_alpha;
                        let resource_icons_visible = resource_icons_visible_for_territory(
                            settings,
                            sw,
                            sh,
                            resource_icon_detail_layout_alpha,
                            &ct.territory.resources,
                        );
                        let label_lift = compute_resource_icon_label_lift_world(
                            hh,
                            resource_icon_detail_layout_alpha,
                            resource_icons_visible,
                        );
                        let tag_y = hq_placement
                            .map_or(loc.midpoint_y() as f32 - label_lift, |(layout, _)| {
                                layout.caption_y
                            });
                        let mut tag_color = name_color_rgba(settings.tag_color, ct.guild_color);
                        tag_color[3] = 0.92 * sizing.alpha;
                        let tag_halo_alpha = 0.68 * sizing.alpha;
                        push_text_line(
                            instances,
                            glyphs,
                            line_height,
                            &fitted,
                            loc.midpoint_x() as f32,
                            tag_y,
                            font_height_world,
                            sizing.max_width_world,
                            tag_tracking_units,
                            tag_color,
                            [0.0, 0.0, 0.0, tag_halo_alpha],
                        );
                        continue;
                    }

                    let Some(sizing) = compute_static_label_sizing(ww, hh) else {
                        continue;
                    };
                    let cx = loc.midpoint_x() as f32;
                    let cy = loc.midpoint_y() as f32;
                    let detail_layout_alpha = sizing.detail_layout_alpha;
                    let tag_size = sizing.tag_size * static_tag_scale;
                    let detail_size = sizing.detail_size * static_name_scale;
                    let px_per_world = scale.max(0.0001);
                    // Keep static label sizing stable in world space; only user scale settings widen
                    // the fit budget a bit to accommodate larger configured text.
                    let max_static_scale = static_tag_scale.max(static_name_scale);
                    let overflow_scale =
                        (1.0 + (max_static_scale - 1.0).max(0.0) * 0.22).clamp(1.0, 1.35);
                    let overflow = overflow_scale;
                    let tag_padding = lerp_f32(3.0, 8.0, detail_layout_alpha);
                    let tag_max_w = if is_hq {
                        hq_label_max_width_world(ww, tag_padding)
                    } else {
                        (ww * overflow - tag_padding).max(STATIC_TAG_MIN_WIDTH_WORLD)
                    };
                    let resource_icon_detail_layout_alpha =
                        compute_label_layout_metrics(sw as f64, sh as f64, false)
                            .detail_layout_alpha;
                    let resource_icons_visible = resource_icons_visible_for_territory(
                        settings,
                        sw,
                        sh,
                        resource_icon_detail_layout_alpha,
                        &ct.territory.resources,
                    );
                    let label_lift = compute_resource_icon_label_lift_world(
                        hh,
                        detail_layout_alpha,
                        resource_icons_visible,
                    );
                    let base_tag_y =
                        lerp_f32(cy, cy - (detail_size + 1.0) * 0.45, detail_layout_alpha)
                            - label_lift;
                    let hq_placement = is_hq.then(|| hq_layout(ct, settings, hq, px_per_world));
                    let tag_y = hq_placement.map_or(base_tag_y, |(layout, _)| layout.caption_y);
                    let (tag, caption_size) = match hq_placement {
                        Some(_) => hq_caption(
                            hq,
                            &ct.territory.guild,
                            &TextFit {
                                glyphs,
                                line_height,
                                tracking_units: tag_tracking_units,
                            },
                            tag_size,
                            tag_max_w,
                            STATIC_TAG_MIN_RENDERED_PX / px_per_world,
                        ),
                        None => (ct.territory.guild.prefix.as_str(), tag_size),
                    };
                    let tag_px = tag_size * px_per_world;
                    if tag_px >= STATIC_TAG_MIN_RENDERED_PX {
                        let tag_color = {
                            let mut c = name_color_rgba(settings.tag_color, ct.guild_color);
                            c[3] = 1.0;
                            c
                        };
                        let tag_halo_boost = 1.0 - smoothstep_f32(9.6, 13.8, tag_px);
                        let tag_halo_alpha = (0.70 - tag_halo_boost * 0.22).clamp(0.42, 0.76);

                        // A tag wider than its territory is narrowed to fit, unless the viewer
                        // keeps it whole.
                        let tag_draw_w = if settings.show_overflowing_tags_and_icons {
                            f32::INFINITY
                        } else {
                            tag_max_w
                        };
                        push_text_line(
                            instances,
                            glyphs,
                            line_height,
                            tag,
                            cx,
                            tag_y,
                            caption_size,
                            tag_draw_w,
                            tag_tracking_units,
                            tag_color,
                            [0.0, 0.0, 0.0, tag_halo_alpha],
                        );
                    }

                    if settings.show_names && detail_layout_alpha > 0.02 {
                        let base_name = if settings.abbreviate_names {
                            if !self.abbreviations.contains_key(name) {
                                self.abbreviations
                                    .insert(name.clone(), abbreviate_name(name));
                            }
                            self.abbreviations[name].as_str()
                        } else {
                            name.as_str()
                        };
                        let name_max_w = if is_hq {
                            hq_label_max_width_world(ww, 10.0)
                        } else {
                            (ww * overflow - 10.0).max(STATIC_NAME_MIN_WIDTH_WORLD)
                        };
                        let units_per_world = line_height / detail_size.max(0.001);
                        let fitted = fit_text_to_units_with_tracking(
                            base_name,
                            name_max_w * units_per_world,
                            glyphs,
                            name_tracking_units,
                        );
                        let name_y = tag_y
                            + tag_size * 0.5
                            + detail_size * STATIC_NAME_BASELINE_GAP_MULTIPLIER;
                        let mut name_rgba = name_color_rgba(settings.name_color, ct.guild_color);
                        name_rgba[3] *=
                            STATIC_NAME_FILL_ALPHA_MULTIPLIER * detail_layout_alpha.clamp(0.0, 1.0);
                        let name_px = detail_size * px_per_world;
                        if name_px < STATIC_NAME_MIN_RENDERED_PX {
                            continue;
                        }
                        let name_halo_boost = 1.0 - smoothstep_f32(8.4, 12.2, name_px);
                        let name_halo_alpha = ((0.68 - name_halo_boost * 0.12)
                            * STATIC_NAME_HALO_ALPHA_MULTIPLIER
                            * detail_layout_alpha.clamp(0.0, 1.0))
                        .clamp(0.0, 0.74);
                        push_text_line(
                            instances,
                            glyphs,
                            line_height,
                            &fitted,
                            cx,
                            name_y,
                            detail_size,
                            name_max_w,
                            name_tracking_units,
                            name_rgba,
                            [0.0, 0.0, 0.0, name_halo_alpha],
                        );
                    }
                }
            }
        }

        self.static_labels.upload(instances);
    }

    /// Build timer glyph instances. Returns the clock second at which the text next changes.
    fn update_dynamic_text_instances(
        &mut self,
        territories: &ClientTerritoryMap,
        vp: &Viewport,
        coverage: &WorldRect,
        settings: &RenderSettings,
        reference_time_secs: i64,
    ) -> i64 {
        let dynamic_label_scale = settings.label_scales.dynamic();
        let hq = HqCrown::from_settings(settings);

        let instances = &mut self.glyph_instances;
        instances.clear();
        if vp.scale < TIMER_VISIBILITY_MIN_SCALE
            || !(settings.show_countdown
                || settings.granular_map_time
                || settings.compound_map_time)
        {
            self.dynamic_labels.count = 0;
            return i64::MAX;
        }
        let scale = vp.scale as f32;
        let mut next_update_secs = i64::MAX;
        let mut text_buf = String::with_capacity(16);
        {
            let glyphs = &self.text.glyphs;
            let line_height = self.text.line_height;
            for ct in territories.values().filter(|ct| in_area(coverage, ct)) {
                let loc = &ct.territory.location;
                let ww = loc.width() as f32;
                let hh = loc.height() as f32;
                let sw = ww * scale;
                let sh = hh * scale;
                let is_hq = headquarters(ct);
                if is_hq && hq.fills(scale) {
                    continue;
                }
                let state =
                    dynamic_text_state(reference_time_secs, ct.territory.acquired.timestamp());
                let next_age = dynamic_label_next_update_age(
                    state.age_secs,
                    settings.show_countdown,
                    settings.granular_map_time,
                    settings.compound_map_time,
                );
                next_update_secs =
                    next_update_secs.min(ct.territory.acquired.timestamp() + next_age);

                let metrics = compute_label_layout_metrics(sw as f64, sh as f64, false);
                let detail_layout_alpha = metrics.detail_layout_alpha;

                let Some(sizing) = compute_dynamic_label_sizing(
                    ww,
                    hh,
                    scale,
                    dynamic_label_scale,
                    state.is_fresh,
                ) else {
                    continue;
                };
                let px_per_world = scale.max(0.0001);
                let time_size = sizing.time_size;
                let cooldown_size = sizing.cooldown_size;
                let time_tracking_units = line_height * DYNAMIC_TIME_LETTER_SPACING_EM;
                let time_max_width = if is_hq {
                    hq_label_max_width_world(ww, 8.0)
                } else {
                    sizing.time_max_width
                };
                let cooldown_max_width = if is_hq {
                    hq_label_max_width_world(ww, 8.0)
                } else {
                    sizing.cooldown_max_width
                };
                let time_px = time_size * px_per_world;
                let cooldown_px = cooldown_size * px_per_world;

                let cx = loc.midpoint_x() as f32;
                let resource_icons_visible = resource_icons_visible_for_territory(
                    settings,
                    sw,
                    sh,
                    detail_layout_alpha,
                    &ct.territory.resources,
                );
                let layout = timer_layout(
                    ct,
                    settings,
                    vp.scale,
                    sizing,
                    state.is_fresh,
                    detail_layout_alpha,
                    resource_icons_visible,
                );
                if let Some(time_y) = layout.time_y {
                    if settings.granular_map_time {
                        write_hms(&mut text_buf, state.age_secs);
                    } else if settings.compound_map_time {
                        write_age_compound(&mut text_buf, state.age_secs);
                    } else {
                        write_age(&mut text_buf, state.age_secs);
                    }
                    let fill_color = if state.is_fresh {
                        let (cr, cg, cb) = COOLDOWN_RGB;
                        [
                            cr as f32 / 255.0,
                            cg as f32 / 255.0,
                            cb as f32 / 255.0,
                            0.95,
                        ]
                    } else {
                        let (tr, tg, tb) =
                            TreasuryLevel::from_held_seconds(state.age_secs).color_rgb();
                        [
                            tr as f32 / 255.0,
                            tg as f32 / 255.0,
                            tb as f32 / 255.0,
                            0.95,
                        ]
                    };
                    push_text_line(
                        instances,
                        glyphs,
                        line_height,
                        &text_buf,
                        cx,
                        time_y,
                        time_size,
                        time_max_width,
                        time_tracking_units,
                        fill_color,
                        [
                            0.0,
                            0.0,
                            0.0,
                            (0.68 - (1.0 - smoothstep_f32(9.5, 14.8, time_px)) * 0.12)
                                .clamp(0.54, 0.76),
                        ],
                    );
                }

                if let Some(cd_y) = layout.cooldown_y {
                    let remaining = COOLDOWN_SECS - state.age_secs;
                    text_buf.clear();
                    let _ = write!(&mut text_buf, "{}:{:02}", remaining / 60, remaining % 60);
                    let (cr, cg, cb) = COOLDOWN_RGB;
                    push_text_line(
                        instances,
                        glyphs,
                        line_height,
                        &text_buf,
                        cx,
                        cd_y,
                        cooldown_size,
                        cooldown_max_width,
                        time_tracking_units,
                        [
                            cr as f32 / 255.0,
                            cg as f32 / 255.0,
                            cb as f32 / 255.0,
                            0.92,
                        ],
                        [
                            0.0,
                            0.0,
                            0.0,
                            (0.70 - (1.0 - smoothstep_f32(10.2, 15.8, cooldown_px)) * 0.12)
                                .clamp(0.56, 0.78),
                        ],
                    );
                }
            }
        }

        self.dynamic_labels.upload(instances);
        next_update_secs
    }

    /// Build icon instances. Returns the clock second at which their layout next changes:
    /// resource icons sit below the timers, whose size and cooldown line depend on whether a
    /// territory is still fresh.
    fn update_icon_instances(
        &mut self,
        territories: &ClientTerritoryMap,
        vp: &Viewport,
        coverage: &WorldRect,
        settings: &RenderSettings,
        reference_time_secs: i64,
    ) -> i64 {
        let dynamic_label_scale = settings.label_scales.dynamic();
        let icon_scale = settings.label_scales.icons();
        let hq = HqCrown::from_settings(settings);
        let Some(renderer) = self.icon_renderer.as_mut() else {
            return i64::MAX;
        };
        let default_ornament_uv = renderer.default_ornament_uv;
        let default_ornament_aspect = renderer.default_ornament_aspect.max(0.2);
        let sequoia_ornament_uv = renderer.sequoia_ornament_uv;
        let sequoia_ornament_aspect = renderer.sequoia_ornament_aspect.max(0.2);
        renderer.instances_buf.clear();
        if vp.scale < LABEL_VISIBILITY_MIN_SCALE {
            renderer.mesh.count = 0;
            return i64::MAX;
        }
        let mut next_change_secs = i64::MAX;

        let scale = vp.scale as f32;
        for ct in territories.values().filter(|ct| in_area(coverage, ct)) {
            let loc = &ct.territory.location;
            let ww = loc.width() as f32;
            let hh = loc.height() as f32;
            let sw = ww * scale;
            let sh = hh * scale;
            let is_hq = headquarters(ct);
            let px_per_world = scale.max(0.0001);
            let cx = loc.midpoint_x() as f32;
            let expanded_hq_crown = is_hq && hq.fills(scale);
            let resource_icon_detail_layout_alpha =
                compute_label_layout_metrics(sw as f64, sh as f64, false).detail_layout_alpha;
            let resource_icons_visible = resource_icons_visible_for_territory(
                settings,
                sw,
                sh,
                resource_icon_detail_layout_alpha,
                &ct.territory.resources,
            );
            if settings.show_territory_ornaments {
                let use_sequoia_ornament =
                    is_sequoia_guild(&ct.territory.guild.name, &ct.territory.guild.prefix);
                let (base_ornament_uv, ornament_aspect, tint) = if use_sequoia_ornament {
                    (
                        sequoia_ornament_uv,
                        sequoia_ornament_aspect,
                        [1.0, 1.0, 1.0, 1.0],
                    )
                } else {
                    (
                        default_ornament_uv,
                        default_ornament_aspect,
                        compute_territory_ornament_tint(ct.guild_color),
                    )
                };
                let ornament_sizing =
                    compute_territory_ornament_sizing(ww, hh, ornament_aspect, icon_scale);
                let corner_w_world = ornament_sizing.corner_w_world;
                let corner_h_world = ornament_sizing.corner_h_world;
                if corner_w_world * px_per_world >= ORNAMENT_MIN_RENDERED_PX
                    && corner_h_world * px_per_world >= ORNAMENT_MIN_RENDERED_PX
                {
                    let inset_world = ornament_sizing.inset_world;
                    let left = loc.left() as f32 + inset_world;
                    let top = loc.top() as f32 + inset_world;
                    let right = loc.left() as f32 + ww - inset_world - corner_w_world;
                    let bottom = loc.top() as f32 + hh - inset_world - corner_h_world;
                    if right >= left + corner_w_world && bottom >= top + corner_h_world {
                        renderer.instances_buf.push(IconInstance {
                            rect: [left, top, corner_w_world, corner_h_world],
                            uv_rect: base_ornament_uv,
                            tint,
                        });
                        renderer.instances_buf.push(IconInstance {
                            rect: [right, top, corner_w_world, corner_h_world],
                            uv_rect: [
                                base_ornament_uv[2],
                                base_ornament_uv[1],
                                base_ornament_uv[0],
                                base_ornament_uv[3],
                            ],
                            tint,
                        });
                        renderer.instances_buf.push(IconInstance {
                            rect: [left, bottom, corner_w_world, corner_h_world],
                            uv_rect: [
                                base_ornament_uv[0],
                                base_ornament_uv[3],
                                base_ornament_uv[2],
                                base_ornament_uv[1],
                            ],
                            tint,
                        });
                        renderer.instances_buf.push(IconInstance {
                            rect: [right, bottom, corner_w_world, corner_h_world],
                            uv_rect: [
                                base_ornament_uv[2],
                                base_ornament_uv[3],
                                base_ornament_uv[0],
                                base_ornament_uv[1],
                            ],
                            tint,
                        });
                    }
                }
            }
            if is_hq
                && let Some((crown_size_world, crown_center_y)) =
                    crown_slot(ct, settings, hq, scale)
                && let Some(crown_uv) = renderer.uv_by_kind.get(&IconKind::HqCrown).copied()
            {
                renderer.instances_buf.push(IconInstance {
                    rect: [
                        cx - crown_size_world * 0.5,
                        crown_center_y - crown_size_world * 0.5,
                        crown_size_world,
                        crown_size_world,
                    ],
                    uv_rect: crown_uv,
                    tint: [1.0, 1.0, 1.0, 1.0],
                });
            }

            if expanded_hq_crown {
                continue;
            }

            if !resource_icons_visible {
                continue;
            }

            let icon_kinds = resource_icon_sequence(&ct.territory.resources);
            if icon_kinds.is_empty() {
                continue;
            }

            let acquired_secs = ct.territory.acquired.timestamp();
            let state = dynamic_text_state(reference_time_secs, acquired_secs);
            if state.is_fresh {
                next_change_secs = next_change_secs.min(acquired_secs + COOLDOWN_SECS);
            }
            let detail_layout_alpha = resource_icon_detail_layout_alpha;
            let overflowing = settings.show_overflowing_tags_and_icons;
            let sizing = match compute_dynamic_label_sizing(
                ww,
                hh,
                scale,
                dynamic_label_scale,
                state.is_fresh,
            ) {
                Some(sizing) => sizing,
                None if overflowing => {
                    dynamic_label_sizing(ww, dynamic_label_scale, state.is_fresh)
                }
                None => continue,
            };
            let layout = timer_layout(
                ct,
                settings,
                vp.scale,
                sizing,
                state.is_fresh,
                detail_layout_alpha,
                resource_icons_visible,
            );

            // Keep resource icons on the same world-space sizing model as the text overlays.
            let icon_size_world = compute_resource_icon_size_world(icon_scale);
            let icon_gap_world = icon_size_world * 1.3;
            let icon_offset_world = lerp_f32(3.0, 4.0, detail_layout_alpha).max(0.0);
            let cooldown_height = if layout.cooldown_y.is_some() {
                sizing.cooldown_size + icon_offset_world
            } else {
                0.0
            };
            let base_icon_y =
                layout.bottom + cooldown_height + icon_size_world * 0.5 + icon_offset_world;
            let icon_y = match compute_resource_icon_center_y_world(
                loc.top() as f32,
                hh,
                detail_layout_alpha,
                base_icon_y,
                icon_size_world,
            ) {
                Some(icon_y) => icon_y,
                None if overflowing => {
                    // Below the tag as drawn, which zoomed out can be taller than the
                    // territory. An HQ's caption is already in the labels above.
                    let caption = caption_metrics(ct, settings, px_per_world);
                    let below_tag = if caption.drawn && !is_hq {
                        caption.center_y
                            + caption.size * 0.5
                            + icon_size_world * 0.5
                            + icon_offset_world
                    } else {
                        base_icon_y
                    };
                    compute_overflowing_resource_icon_center_y_world(
                        loc.top() as f32,
                        hh,
                        detail_layout_alpha,
                        base_icon_y.max(below_tag),
                        icon_size_world,
                    )
                }
                None => continue,
            };
            let total_w = (icon_kinds.len() as f32 - 1.0) * icon_gap_world + icon_size_world;
            let mut dx = cx - total_w / 2.0;
            for kind in icon_kinds {
                let Some(uv) = renderer.uv_by_kind.get(&kind).copied() else {
                    continue;
                };
                renderer.instances_buf.push(IconInstance {
                    rect: [
                        dx,
                        icon_y - icon_size_world / 2.0,
                        icon_size_world,
                        icon_size_world,
                    ],
                    uv_rect: uv,
                    tint: [1.0, 1.0, 1.0, 1.0],
                });
                dx += icon_gap_world;
            }
        }

        renderer.mesh.upload(&renderer.instances_buf);
        next_change_secs
    }

    /// Draws a frame, first rebuilding the cached layers named in `rebuild`.
    pub fn render(&mut self, frame: &Frame, rebuild: Rebuild) -> FrameOutcome {
        let vp = frame.camera;
        let now = frame.now_ms;
        let mut stats = DrawStats::default();

        // CSS pixel dimensions for viewport/culling (shaders work in CSS space)
        let w = self.width as f32 / self.dpr;
        let h = self.height as f32 / self.dpr;

        let tiles_pending = self.terrain.sync(&self.device, frame.tiles);
        let next_refresh = self.rebuild_layers(frame, rebuild, &mut stats);
        let viewport = ViewportUniform {
            offset: [vp.offset_x as f32, vp.offset_y as f32],
            scale: vp.scale as f32,
            time: self.shader_time(now),
            resolution: [w, h],
            cooldown: self.cooldown_uniform(frame),
            interaction: self.interaction(frame),
            territory: {
                let (fade, solid) = frame.settings.territory_fill();
                [fade, solid]
            },
            dpr: self.dpr,
            y_flip: CANVAS_Y_FLIP,
        };
        // A pulse asks for frames only while some cooldown is in its final seconds. The ends
        // are looked at, and built, only when a pulse is possible at all.
        let pulsing = viewport.cooldown[1] as u32 & COOLDOWN_PULSE != 0
            && self
                .cooldown_ends
                .get(
                    frame.territory_revision,
                    !frame.settings.suppress_cooldown_visuals,
                    || {
                        frame
                            .territories
                            .values()
                            .map(|ct| ct.territory.acquired.timestamp())
                    },
                )
                .pulsing_at(frame.clock_secs);
        let outcome = FrameOutcome {
            animating: now < self.max_anim_end_ms || tiles_pending || pulsing,
            next_refresh,
        };

        let projection = ConnectionProjection::new(frame.settings, vp.scale);
        if projection.visible() && (self.lines.count > 0 || self.triangles.count > 0) {
            stats.bytes_uploaded += self.projection.write(&ConnectionProjectionUniform {
                world_per_px: projection.world_per_px,
                fade: projection.fade,
                _pad: [0.; 2],
            });
        }
        let device = &self.device;
        let gl = &device.gl;
        device.canvas(self.width, self.height);
        gl.enable(Gl::BLEND);
        gl.clear_color(0.047, 0.055, 0.090, 1.);
        gl.clear(Gl::COLOR_BUFFER_BIT);
        stats.bytes_uploaded += self.viewport.write(&viewport);
        self.viewport.bind(0);
        self.terrain.draw(
            device,
            frame.tiles,
            |[x, y, tw, th]| {
                if let Some((x1, y1, x2, y2)) = frame.territory_bounds {
                    let margin = 300.;
                    if f64::from(x + tw) < x1 - margin
                        || f64::from(y + th) < y1 - margin
                        || f64::from(x) > x2 + margin
                        || f64::from(y) > y2 + margin
                    {
                        return false;
                    }
                }
                let sx = x * viewport.scale + viewport.offset[0];
                let sy = y * viewport.scale + viewport.offset[1];
                let sw = tw * viewport.scale;
                let sh = th * viewport.scale;
                sx + sw >= 0. && sy + sh >= 0. && sx <= w && sy <= h && sw >= 4. && sh >= 4.
            },
            &mut stats,
        );
        self.draw_world(projection.visible(), &mut stats);
        self.draw_glows(frame, &mut stats);
        let claims = frame.settings.show_claim_labels && claim_label_zoom_active(vp.scale);
        if claims {
            self.draw_icons(&mut stats);
        }
        for layer in [&self.static_labels, &self.dynamic_labels] {
            if layer.count == 0 {
                continue;
            }
            for (program, mask) in &self.text.masks {
                program.bind();
                mask.bind(0);
                layer.draw_instances();
                stats.draw();
            }
        }
        if !claims {
            self.draw_icons(&mut stats);
        }

        if let Some(layout) = frame.minimap {
            self.draw_minimap(layout, frame, viewport, projection.visible(), &mut stats);
        } else {
            self.minimap = None;
        }
        stats.bytes_uploaded += self.markers.sync(frame.markers);
        if self
            .markers
            .prepare(vp, (f64::from(w), f64::from(h)), self.dpr)
        {
            stats.draw_calls += self.markers.draw();
        }
        stats.bytes_uploaded += self.overlay.sync(&self.device, frame, self.dpr);
        stats.draw_calls += self.overlay.draw();
        let frame_cpu_ms = (js_sys::Date::now() - now).max(0.0);
        let fps_estimate = if self.last_render_time_ms > 0.0 {
            let dt = (now - self.last_render_time_ms).max(0.0001);
            1000.0 / dt
        } else {
            0.0
        };
        self.last_render_time_ms = now;

        let text_instances = self.static_labels.count + self.dynamic_labels.count;
        self.frame_metrics = FrameMetrics {
            frame_cpu_ms,
            draw_calls: stats.draw_calls,
            tile_draw_calls: stats.tile_draw_calls,
            bytes_uploaded: stats.bytes_uploaded,
            resolution_scale: self.dpr,
            territory_instances: self.territories.count,
            text_instances,
            fps_estimate,
        };

        outcome
    }

    fn draw_world(&self, connections: bool, stats: &mut DrawStats) {
        if self.territories.count > 0 {
            self.territory.bind();
            self.territories.draw_instances();
            stats.draw();
        }
        if connections {
            self.connection.bind();
            self.projection.bind(1);
            for (mesh, mode) in [(&self.lines, Gl::LINES), (&self.triangles, Gl::TRIANGLES)] {
                if mesh.count > 0 {
                    mesh.draw(mode);
                    stats.draw();
                }
            }
        }
    }

    fn draw_icons(&self, stats: &mut DrawStats) {
        if let Some(icons) = self.icon_renderer.as_ref().filter(|i| i.mesh.count > 0) {
            self.icon.bind();
            icons.texture.bind(0);
            icons.mesh.draw_instances();
            stats.draw();
        }
    }

    fn draw_glows(&self, frame: &Frame, stats: &mut DrawStats) {
        let hovered = frame.hovered.filter(|name| frame.selected != Some(*name));
        for (name, selected) in [(frame.selected, true), (hovered, false)] {
            let Some(ct) = name.and_then(|name| frame.territories.get(name)) else {
                continue;
            };
            let loc = &ct.territory.location;
            let (r, g, b) = ct.guild_color;
            let [r, g, b] = [r, g, b].map(|v| f32::from(v) / 255.);
            let pad = (if selected { 8.0 } else { 5.0 }) / frame.camera.scale as f32;
            self.glow.bind();
            stats.bytes_uploaded += self.glow_params.write(&GlowUniform {
                rect: [
                    loc.left() as f32 - pad,
                    loc.top() as f32 - pad,
                    loc.width() as f32 + 2. * pad,
                    loc.height() as f32 + 2. * pad,
                ],
                glow_color: [r, g, b, if selected { 0.35 } else { 0.25 }],
                expand: if selected { 6. } else { 5. },
                falloff: if selected { 0.03 } else { 0.035 },
                ring_width: if selected { 1.5 } else { 1. },
                fill_tint_alpha: if selected { 0.02 } else { 0. },
                fill_tint_rgb: [r, g, b],
                _pad: 0.,
            });
            self.glow_params.bind(1);
            self.device.quad();
            stats.draw();
        }
    }

    /// Seconds since init, as the shaders' animation clock.
    fn shader_time(&self, now_ms: f64) -> f32 {
        ((now_ms - self.start_time_ms) / 1000.0) as f32
    }

    /// The hovered and selected territories, as indices into the territory instances.
    fn interaction(&self, frame: &Frame) -> [i32; 4] {
        [
            self.instance_index.of(frame.hovered),
            self.instance_index.of(frame.selected),
            0,
            0,
        ]
    }

    /// The timer clock relative to init, which drives the cooldown borders.
    fn shader_reference_time(&self, clock_secs: i64) -> f32 {
        (clock_secs as f64 - self.start_time_ms / 1000.0) as f32
    }

    /// The uniform pair the territory shader times cooldowns with: the timer clock, and
    /// whether they show the fill and may pulse.
    fn cooldown_uniform(&self, frame: &Frame) -> [f32; 2] {
        let settings = frame.settings;
        let fill = settings.cooldown_fill(frame.heat.is_some());
        let flags = if fill { COOLDOWN_FILL } else { 0 }
            | if fill && settings.cooldown_pulse {
                COOLDOWN_PULSE
            } else {
                0
            };
        [self.shader_reference_time(frame.clock_secs), flags as f32]
    }

    fn rebuild_layers(
        &mut self,
        frame: &Frame,
        mut rebuild: Rebuild,
        stats: &mut DrawStats,
    ) -> NextRefresh {
        let settings = frame.settings;
        let camera = frame.camera;
        let coverage = &frame.label_coverage;
        if (self.font_dirty || self.text.readable != settings.readable_font)
            && let Some(text) = Self::build_glyph_atlas(&self.device.gl, settings.readable_font)
        {
            self.text = text;
            self.font_dirty = false;
            rebuild.static_labels = true;
            rebuild.dynamic_labels = true;
        }
        if self.icon_renderer.is_none()
            && let Some(icons) = frame.icons
        {
            self.icon_renderer = Self::init_icon_renderer(&self.device, icons);
            rebuild.icons = true;
        }
        if rebuild.territories {
            self.update_instances(frame);
            stats.bytes_uploaded += size_of_val(self.instances_buf.as_slice()) as u64;
        }
        if rebuild.connections {
            self.connection_mesh.rebuild(frame.territories, settings);
            stats.bytes_uploaded += self.lines.upload(&self.connection_mesh.lines);
            stats.bytes_uploaded += self.triangles.upload(&self.connection_mesh.triangles);
        }
        if rebuild.static_labels {
            self.update_static_text_instances(
                frame.territories,
                frame.territory_revision,
                camera,
                coverage,
                settings,
            );
            stats.bytes_uploaded += size_of_val(self.glyph_instances.as_slice()) as u64;
        }
        let mut next = NextRefresh::default();
        if rebuild.dynamic_labels {
            next.dynamic_labels = Some(self.update_dynamic_text_instances(
                frame.territories,
                camera,
                coverage,
                settings,
                frame.clock_secs,
            ));
            stats.bytes_uploaded += size_of_val(self.glyph_instances.as_slice()) as u64;
        }
        if rebuild.icons && self.icon_renderer.is_some() {
            next.icons = Some(self.update_icon_instances(
                frame.territories,
                camera,
                coverage,
                settings,
                frame.clock_secs,
            ));
            if let Some(icons) = &self.icon_renderer {
                stats.bytes_uploaded += size_of_val(icons.instances_buf.as_slice()) as u64;
            }
        }
        next
    }

    fn draw_minimap(
        &mut self,
        layout: MinimapLayout,
        frame: &Frame,
        main: ViewportUniform,
        connections: bool,
        stats: &mut DrawStats,
    ) {
        let [x, y, w, h] = layout.scissor;
        let dpr = layout.device_pixel_ratio;
        let device = &self.device;
        let gl = &device.gl;
        let mini = ViewportUniform {
            offset: layout.offset,
            scale: layout.scale,
            territory: FULL_TERRITORY,
            ..main
        };
        let (x1, y1, x2, y2) = layout.world;
        let quad = |x1: f32, y1: f32, x2: f32, y2: f32, color| {
            [[x1, y1], [x2, y1], [x2, y2], [x1, y2]].map(|world| ConnectionVertex {
                world,
                color,
                offset: [0.; 2],
                spread: [0.; 2],
            })
        };
        if self
            .minimap
            .as_ref()
            .is_none_or(|m| m.layout != layout || m.tiles_revision != self.terrain.revision)
        {
            let Some(texture) = Texture::new(gl, (w, h), Gl::RGBA8, 1) else {
                return;
            };
            device.target(&texture, 0);
            gl.viewport(0, 0, w as i32, h as i32);
            gl.clear_color(0., 0., 0., 0.);
            gl.clear(Gl::COLOR_BUFFER_BIT);
            stats.bytes_uploaded += self.viewport.write(&ViewportUniform {
                offset: [
                    layout.offset[0] - x as f32 / dpr,
                    layout.offset[1] - y as f32 / dpr,
                ],
                resolution: [w as f32 / dpr, h as f32 / dpr],
                y_flip: TEXTURE_Y_FLIP,
                ..mini
            });
            self.connection.bind();
            self.neutral.bind(1);
            stats.bytes_uploaded += self.minimap_rect.upload(&quad(
                x1 as f32 - 200.,
                y1 as f32 - 200.,
                x2 as f32 + 200.,
                y2 as f32 + 200.,
                [19. / 255., 22. / 255., 31. / 255., 0.88],
            ));
            self.minimap_rect.draw(Gl::TRIANGLE_FAN);
            stats.draw();
            self.terrain.draw(device, frame.tiles, |_| true, stats);
            self.minimap = Some(MinimapTerrain {
                layout,
                tiles_revision: self.terrain.revision,
                texture,
            });
        }
        let Some(terrain) = &self.minimap else { return };
        let bottom = self.height.saturating_sub(y + h) as i32;
        gl.bind_framebuffer(Gl::FRAMEBUFFER, None);
        gl.viewport(x as i32, bottom, w as i32, h as i32);
        gl.enable(Gl::SCISSOR_TEST);
        gl.scissor(x as i32, bottom, w as i32, h as i32);
        self.blit.bind();
        terrain.texture.bind(0);
        device.blend(Gl::ONE);
        device.quad();
        stats.draw();
        device.blend(Gl::SRC_ALPHA);
        device.canvas(self.width, self.height);
        stats.bytes_uploaded += self.viewport.write(&mini);
        self.draw_world(connections, stats);
        let [width, height] = main.resolution;
        let visible = frame.camera.visible(f64::from(width), f64::from(height));
        let left = visible.left.max(x1);
        let top = visible.top.max(y1);
        let right = visible.right.min(x2);
        let bottom = visible.bottom.min(y2);
        if right > left && bottom > top {
            self.connection.bind();
            self.neutral.bind(1);
            stats.bytes_uploaded += self.minimap_rect.upload(&quad(
                left as f32,
                top as f32,
                right as f32,
                bottom as f32,
                [245. / 255., 197. / 255., 66. / 255., 0.95],
            ));
            self.minimap_rect.draw(Gl::LINE_LOOP);
            stats.draw();
        }
        gl.disable(Gl::SCISSOR_TEST);
        stats.bytes_uploaded += self.viewport.write(&main);
    }
}

/// Draw-call and upload accounting for one frame.
#[derive(Default)]
struct DrawStats {
    draw_calls: u32,
    tile_draw_calls: u32,
    bytes_uploaded: u64,
}

impl DrawStats {
    fn draw(&mut self) {
        self.draw_calls = self.draw_calls.saturating_add(1);
    }

    fn tile_draw(&mut self) {
        self.draw();
        self.tile_draw_calls = self.tile_draw_calls.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SEQUOIA_ORNAMENT_FALLBACK_GOLD, derive_sequoia_ornament_gold,
        is_sequoia_ornament_neutral_highlight, ornament_mask_alpha,
    };

    #[test]
    fn derives_sequoia_gold_from_existing_warm_accents() {
        let pixels = vec![
            236, 189, 74, 255, 201, 158, 57, 255, 242, 238, 232, 255, 0, 0, 0, 0,
        ];
        let derived = derive_sequoia_ornament_gold(&pixels, 4, 0, 4, 1);

        assert!((220..=236).contains(&derived[0]));
        assert!((170..=189).contains(&derived[1]));
        assert!((60..=74).contains(&derived[2]));
    }

    #[test]
    fn falls_back_to_default_gold_without_warm_samples() {
        let pixels = vec![
            242, 240, 236, 255, 230, 228, 224, 255, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(
            derive_sequoia_ornament_gold(&pixels, 4, 0, 4, 1),
            SEQUOIA_ORNAMENT_FALLBACK_GOLD
        );
    }

    #[test]
    fn only_neutral_bright_sequoia_pixels_get_recolored() {
        let white_alpha = ornament_mask_alpha(242, 240, 236, 255);
        let gold_alpha = ornament_mask_alpha(236, 189, 74, 255);

        assert!(is_sequoia_ornament_neutral_highlight(
            242,
            240,
            236,
            white_alpha
        ));
        assert!(!is_sequoia_ornament_neutral_highlight(
            236, 189, 74, gold_alpha
        ));
    }
}
