use crate::settings::RenderSettings;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub const STATIC_NAME_BASELINE_GAP_MULTIPLIER: f32 = 1.0;
pub const STATIC_NAME_MIN_RENDERED_PX: f32 = 12.0;

const STATIC_TAG_SIZE_WORLD: f32 = 24.0;
const STATIC_NAME_SIZE_WORLD: f32 = 21.5;
const FAR_ZOOM_TAG_MIN_SCREEN_W: f32 = 11.0;
const FAR_ZOOM_TAG_MIN_SCREEN_H: f32 = 8.0;
const FAR_ZOOM_TAG_MIN_RENDERED_PX: f32 = 7.5;
/// Zoomed out past this, tags stop shrinking with the map and hold their size on screen.
const FAR_ZOOM_TAG_HOLD_SCALE: f32 = 0.5;
/// Width, in tag heights, a held tag above 100% keeps for a letter and an ellipsis.
const FAR_ZOOM_TAG_MIN_WIDTH_EMS: f32 = 2.0;
const FAR_ZOOM_TAG_BOX_W_FRACTION: f32 = 0.92;
const FAR_ZOOM_TAG_BOX_H_FRACTION: f32 = 0.82;
const DYNAMIC_TAG_SIZE_WORLD: f32 = 24.0;
const DYNAMIC_DETAIL_SIZE_WORLD: f32 = 21.5;
const DYNAMIC_TIME_SIZE_WORLD: f32 = 20.5;
const DYNAMIC_COOLDOWN_SIZE_WORLD: f32 = 23.0;
const DYNAMIC_LINE_GAP_WORLD: f32 = 6.0;
const DYNAMIC_TIME_MIN_WIDTH_WORLD: f32 = 108.0;
const DYNAMIC_COOLDOWN_MIN_WIDTH_WORLD: f32 = 132.0;
const DYNAMIC_TIME_STALE_SCALE: f32 = 0.96;
const RESOURCE_ICON_SIZE_WORLD: f32 = 29.0;
const RESOURCE_ICON_LABEL_LIFT_BOX_FRACTION: f32 = 0.22;
const RESOURCE_ICON_LABEL_LIFT_MAX_WORLD: f32 = 26.0;
const RESOURCE_ICON_LOWER_ANCHOR_START_RATIO: f32 = 0.62;
const RESOURCE_ICON_LOWER_ANCHOR_END_RATIO: f32 = 0.70;
const RESOURCE_ICON_EDGE_PADDING_WORLD: f32 = 3.0;
const ORNAMENT_INSET_WORLD: f32 = 3.0;
const ORNAMENT_CORNER_SHORT_SIDE_WORLD: f32 = 42.0;
const ORNAMENT_TINY_FIT_START_WORLD: f32 = 54.0;
const ORNAMENT_TINY_FIT_END_WORLD: f32 = 104.0;
const ORNAMENT_TINY_FIT_BOX_FRACTION: f32 = 0.48;
const ORNAMENT_SIZE_RAMP_START_WORLD: f32 = 54.0;
const ORNAMENT_SIZE_RAMP_END_WORLD: f32 = 220.0;
const ORNAMENT_SIZE_RAMP_MAX_SCALE: f32 = 1.65;
const ORNAMENT_TINT_ALPHA: f32 = 0.86;
const ORNAMENT_TINT_LIGHTEN_BASE: f32 = 0.04;
const ORNAMENT_TINT_LIGHTEN_DARK_BOOST: f32 = 0.12;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticLabelSizing {
    height: f32,
    pub detail_layout_alpha: f32,
    pub tag_size: f32,
    pub detail_size: f32,
}

pub fn tag_detail_progress(scale: f32) -> f32 {
    let end = crate::claim_labels::CLAIM_LABEL_MAX_SCALE as f32;
    smoothstep_f32(end * 0.7, end, scale)
}

impl StaticLabelSizing {
    pub fn tag_y(self, cy: f32, scale: f32, settings: &RenderSettings, icon_lift: f32) -> f32 {
        let shift = (self.detail_size * settings.label_scales.static_name() + 1.0) * 0.45;
        let lift = shift * self.detail_layout_alpha * tag_detail_progress(scale) + icon_lift;
        if settings.show_overflowing_tags_and_icons {
            return cy - lift;
        }
        let mut line = self.tag_size * settings.label_scales.static_tag();
        if settings.show_far_zoom_territory_tags && scale < FAR_ZOOM_TAG_HOLD_SCALE {
            line = (line * FAR_ZOOM_TAG_HOLD_SCALE).max(FAR_ZOOM_TAG_MIN_RENDERED_PX) / scale;
        }
        cy - lift.min(((self.height - line) * 0.5).max(0.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FarZoomTagSizing {
    pub font_height_world: f32,
    /// The widest the tag is drawn: past it, it is shortened. Unbounded for a viewer who keeps
    /// tags that do not fit.
    pub max_width_world: f32,
    /// The width the territory offers its caption, which an HQ's guild name must fit in to be
    /// drawn instead of the tag.
    pub fit_width_world: f32,
    pub alpha: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicLabelSizing {
    pub tag_size: f32,
    pub detail_size: f32,
    pub time_size: f32,
    pub cooldown_size: f32,
    pub line_gap: f32,
    pub time_max_width: f32,
    pub cooldown_max_width: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerritoryOrnamentSizing {
    pub inset_world: f32,
    pub corner_w_world: f32,
    pub corner_h_world: f32,
}

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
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
fn static_label_visible(ww: f32, hh: f32) -> bool {
    if ww < 8.0 || hh < 6.0 {
        return false;
    }
    true
}

#[inline]
fn dynamic_label_visible(sw: f32, sh: f32) -> bool {
    sw >= 28.0 && sh >= 18.0
}

#[inline]
fn timer_max_width_world(ww: f32, min_width: f32) -> f32 {
    (ww - 8.0).max(min_width)
}

pub fn compute_static_label_sizing(ww: f32, hh: f32) -> Option<StaticLabelSizing> {
    if !static_label_visible(ww, hh) {
        return None;
    }
    let detail_layout_x = smoothstep_f32(14.0, 36.0, ww);
    let detail_layout_y = smoothstep_f32(9.0, 24.0, hh);
    let detail_layout_alpha = (detail_layout_x * detail_layout_y).sqrt();

    Some(StaticLabelSizing {
        height: hh,
        detail_layout_alpha,
        tag_size: STATIC_TAG_SIZE_WORLD,
        detail_size: STATIC_NAME_SIZE_WORLD,
    })
}

/// A zoomed-out guild tag in a territory `sw` x `sh` CSS pixels on screen at camera `scale`.
/// A territory too small for its tag fades it, fits it to its height and width (shortening it
/// with an ellipsis where it is wider) or, smallest, leaves it out (`None`). With
/// `show_overflowing`, such a tag is drawn whole and opaque at the size it has where it fits,
/// past the territory's edges; a tag that fits is sized as without it.
pub fn compute_far_zoom_tag_sizing(
    sw: f32,
    sh: f32,
    scale: f32,
    tag_scale: f32,
    show_overflowing: bool,
) -> Option<FarZoomTagSizing> {
    if !sw.is_finite() || !sh.is_finite() || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    if !tag_scale.is_finite() {
        return None;
    }

    let box_w_px = sw * FAR_ZOOM_TAG_BOX_W_FRACTION;
    let box_h_px = sh * FAR_ZOOM_TAG_BOX_H_FRACTION;
    let fits = sw >= FAR_ZOOM_TAG_MIN_SCREEN_W
        && sh >= FAR_ZOOM_TAG_MIN_SCREEN_H
        && box_h_px >= FAR_ZOOM_TAG_MIN_RENDERED_PX;
    if !fits && !show_overflowing {
        return None;
    }
    // The room the tag is sized to: none of the territory's, for an overflowing tag.
    let (max_font_px, max_held_w_px) = if show_overflowing {
        (f32::INFINITY, f32::INFINITY)
    } else {
        (box_h_px, box_w_px)
    };

    // The static tag's size at the map's zoom, never smaller than its size at the hold zoom.
    // Only that held size is fitted to the territory, so the tag zooms with the map into the
    // static tag at the handover without changing size. Above 100% the held size grows only
    // while the territory's width still holds a letter and an ellipsis, so a larger size never
    // shortens a tag to nothing.
    let held_px = |tag_scale: f32| {
        (STATIC_TAG_SIZE_WORLD * tag_scale * FAR_ZOOM_TAG_HOLD_SCALE)
            .min(max_font_px)
            .max(FAR_ZOOM_TAG_MIN_RENDERED_PX)
    };
    let held = held_px(tag_scale.min(1.0))
        .max(held_px(tag_scale).min(max_held_w_px / FAR_ZOOM_TAG_MIN_WIDTH_EMS));
    let font_px = (STATIC_TAG_SIZE_WORLD * tag_scale * scale).max(held);
    let fit_width_px = box_w_px.max(font_px * 1.6);
    let (max_width_px, alpha) = if show_overflowing {
        (f32::INFINITY, 1.0)
    } else {
        (
            fit_width_px,
            smoothstep_f32(8.0, 14.0, sh).min(smoothstep_f32(11.0, 22.0, sw)),
        )
    };

    Some(FarZoomTagSizing {
        font_height_world: font_px / scale,
        max_width_world: max_width_px / scale,
        fit_width_world: fit_width_px / scale,
        alpha,
    })
}

pub fn static_name_bottom_bound(
    settings: &RenderSettings,
    ww: f32,
    hh: f32,
    cy: f32,
    px_per_world: f32,
    icon_lift: f32,
) -> Option<f32> {
    if !settings.show_names {
        return None;
    }

    let sizing = compute_static_label_sizing(ww, hh)?;
    let detail_layout_alpha = sizing.detail_layout_alpha;
    if detail_layout_alpha <= 0.02 {
        return None;
    }
    let tag_size = sizing.tag_size * settings.label_scales.static_tag();
    let detail_size = sizing.detail_size * settings.label_scales.static_name();
    if detail_size * px_per_world < STATIC_NAME_MIN_RENDERED_PX {
        return None;
    }

    let tag_y = sizing.tag_y(cy, px_per_world, settings, icon_lift);
    let name_y = tag_y + tag_size * 0.5 + detail_size * STATIC_NAME_BASELINE_GAP_MULTIPLIER;
    Some(name_y + detail_size * 0.5)
}

pub fn compute_dynamic_label_sizing(
    ww: f32,
    hh: f32,
    scale: f32,
    dynamic_label_scale: f32,
    is_fresh: bool,
) -> Option<DynamicLabelSizing> {
    let sw = ww * scale;
    let sh = hh * scale;
    if !dynamic_label_visible(sw, sh) {
        return None;
    }
    Some(dynamic_label_sizing(ww, dynamic_label_scale, is_fresh))
}

/// The timer lines' sizes for a territory `ww` world units wide, whether or not it has room
/// on screen to show them: what overflowing resource icons are placed below.
pub fn dynamic_label_sizing(
    ww: f32,
    dynamic_label_scale: f32,
    is_fresh: bool,
) -> DynamicLabelSizing {
    let tag_size = DYNAMIC_TAG_SIZE_WORLD * dynamic_label_scale;
    let detail_size = DYNAMIC_DETAIL_SIZE_WORLD * dynamic_label_scale;
    let time_size_base = DYNAMIC_TIME_SIZE_WORLD * dynamic_label_scale;
    let time_size = if is_fresh {
        time_size_base
    } else {
        (time_size_base * DYNAMIC_TIME_STALE_SCALE).max(5.6)
    };
    let cooldown_size = DYNAMIC_COOLDOWN_SIZE_WORLD * dynamic_label_scale;
    let line_gap = DYNAMIC_LINE_GAP_WORLD * dynamic_label_scale;

    DynamicLabelSizing {
        tag_size,
        detail_size,
        time_size,
        cooldown_size,
        line_gap,
        time_max_width: timer_max_width_world(ww, DYNAMIC_TIME_MIN_WIDTH_WORLD),
        cooldown_max_width: timer_max_width_world(ww, DYNAMIC_COOLDOWN_MIN_WIDTH_WORLD),
    }
}

pub fn compute_resource_icon_size_world(icon_scale: f32) -> f32 {
    (RESOURCE_ICON_SIZE_WORLD * icon_scale.max(0.0)).max(1.0)
}

#[derive(Default)]
pub struct ResourceRow {
    pub lift: f32,
    pub opacity: f32,
}

impl ResourceRow {
    pub fn layout(ww: f32, hh: f32, scale: f32, overflowing: bool) -> Self {
        let sw = ww * scale;
        let sh = hh * scale;
        let (progress, opacity) = if overflowing {
            let layout =
                crate::label_layout::compute_label_layout_metrics(sw.into(), sh.into(), false);
            (layout.detail_layout_alpha, 1.0)
        } else {
            let room = (sw / 55.0).min(sh / 35.0);
            (
                smoothstep_f32(0.65, 1.0, room),
                smoothstep_f32(1.0, 1.12, room),
            )
        };
        let lift =
            (hh * RESOURCE_ICON_LABEL_LIFT_BOX_FRACTION).min(RESOURCE_ICON_LABEL_LIFT_MAX_WORLD);
        Self {
            lift: lift * progress,
            opacity,
        }
    }
}

/// The centre of a territory's row of resource icons: no higher than `base_center_y`, below
/// its labels, and in the lower part of the territory. `None` where the row would not fit
/// inside it.
pub fn compute_resource_icon_center_y_world(
    territory_top: f32,
    territory_height: f32,
    detail_layout_alpha: f32,
    base_center_y: f32,
    icon_size_world: f32,
) -> Option<f32> {
    let territory_height = territory_height.max(0.0);
    let icon_half = icon_size_world.max(1.0) * 0.5;
    let bottom_limit =
        territory_top + territory_height - icon_half - RESOURCE_ICON_EDGE_PADDING_WORLD;
    let center_y = compute_overflowing_resource_icon_center_y_world(
        territory_top,
        territory_height,
        detail_layout_alpha,
        base_center_y,
        icon_size_world,
    );
    let top_limit = territory_top + icon_half + RESOURCE_ICON_EDGE_PADDING_WORLD;
    (bottom_limit > top_limit && center_y <= bottom_limit).then_some(center_y)
}

/// [`compute_resource_icon_center_y_world`] for a row kept where it does not fit: where it
/// would go in a territory tall enough, hanging past this one's bottom edge.
pub fn compute_overflowing_resource_icon_center_y_world(
    territory_top: f32,
    territory_height: f32,
    detail_layout_alpha: f32,
    base_center_y: f32,
    icon_size_world: f32,
) -> f32 {
    let territory_height = territory_height.max(0.0);
    let icon_half = icon_size_world.max(1.0) * 0.5;
    let top_limit = territory_top + icon_half + RESOURCE_ICON_EDGE_PADDING_WORLD;
    let lower_anchor = territory_top
        + territory_height
            * lerp_f32(
                RESOURCE_ICON_LOWER_ANCHOR_START_RATIO,
                RESOURCE_ICON_LOWER_ANCHOR_END_RATIO,
                detail_layout_alpha,
            );
    base_center_y.max(lower_anchor).max(top_limit)
}

pub fn compute_territory_ornament_sizing(
    ww: f32,
    hh: f32,
    ornament_aspect: f32,
    icon_scale: f32,
) -> TerritoryOrnamentSizing {
    let territory_short_side = ww.min(hh).max(1.0);
    let size_ramp = smoothstep_f32(
        ORNAMENT_SIZE_RAMP_START_WORLD,
        ORNAMENT_SIZE_RAMP_END_WORLD,
        territory_short_side,
    );
    let short_side_world = (ORNAMENT_CORNER_SHORT_SIDE_WORLD
        * lerp_f32(1.0, ORNAMENT_SIZE_RAMP_MAX_SCALE, size_ramp)
        * icon_scale.max(0.0))
    .max(1.0);
    let aspect = ornament_aspect.max(0.01);
    let (corner_w_world, corner_h_world) = if aspect >= 1.0 {
        (short_side_world * aspect, short_side_world)
    } else {
        (short_side_world, short_side_world / aspect)
    };
    let available_w = (ww - ORNAMENT_INSET_WORLD * 2.0).max(2.0);
    let available_h = (hh - ORNAMENT_INSET_WORLD * 2.0).max(2.0);
    let fit_w = ((available_w * ORNAMENT_TINY_FIT_BOX_FRACTION) / corner_w_world.max(0.001))
        .clamp(0.0, 1.0);
    let fit_h = ((available_h * ORNAMENT_TINY_FIT_BOX_FRACTION) / corner_h_world.max(0.001))
        .clamp(0.0, 1.0);
    let pair_fit_w = ((available_w * 0.5) / corner_w_world.max(0.001)).clamp(0.0, 1.0);
    let pair_fit_h = ((available_h * 0.5) / corner_h_world.max(0.001)).clamp(0.0, 1.0);
    let tiny_fit = 1.0
        - smoothstep_f32(
            ORNAMENT_TINY_FIT_START_WORLD,
            ORNAMENT_TINY_FIT_END_WORLD,
            territory_short_side,
        );
    let fit_scale = lerp_f32(1.0, fit_w.min(fit_h), tiny_fit).min(pair_fit_w.min(pair_fit_h));
    TerritoryOrnamentSizing {
        inset_world: ORNAMENT_INSET_WORLD,
        corner_w_world: corner_w_world * fit_scale,
        corner_h_world: corner_h_world * fit_scale,
    }
}

pub fn compute_territory_ornament_tint(guild_rgb: (u8, u8, u8)) -> [f32; 4] {
    let (r, g, b) = guild_rgb;
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let luminance = 0.299 * rf + 0.587 * gf + 0.114 * bf;
    let dark_boost = (1.0 - luminance).clamp(0.0, 1.0);
    let lighten = ORNAMENT_TINT_LIGHTEN_BASE + dark_boost * ORNAMENT_TINT_LIGHTEN_DARK_BOOST;
    [
        lerp_f32(rf, 1.0, lighten),
        lerp_f32(gf, 1.0, lighten),
        lerp_f32(bf, 1.0, lighten),
        ORNAMENT_TINT_ALPHA,
    ]
}

/// A teammate's head on the map, world units: a little over half the shortest side of the
/// smallest territory (40), so a head never covers a territory, near the resource icons' size.
pub const TEAMMATE_HEAD_SIZE_WORLD: f64 = 24.0;

/// A teammate head's edge on screen, CSS pixels, at camera `scale`: the size the map gives it,
/// and never smaller than `min_px`, so heads stay findable when zoomed out.
pub fn teammate_head_px(min_px: f64, scale: f64) -> f64 {
    (TEAMMATE_HEAD_SIZE_WORLD * scale).max(min_px)
}

#[cfg(test)]
mod tests {
    use super::{
        ResourceRow, compute_dynamic_label_sizing, compute_far_zoom_tag_sizing,
        compute_overflowing_resource_icon_center_y_world, compute_resource_icon_center_y_world,
        compute_static_label_sizing, compute_territory_ornament_sizing,
        compute_territory_ornament_tint, dynamic_label_sizing, teammate_head_px,
    };

    fn assert_close(actual: f32, expected: f32) {
        let diff = (actual - expected).abs();
        assert!(
            diff < 1e-4,
            "expected {expected}, got {actual} (diff: {diff})"
        );
    }

    #[test]
    fn teammate_heads_keep_their_floor_far_out_and_follow_the_map_when_close() {
        // Far out the floor holds; once the map makes a head larger, it grows with the map.
        assert_eq!(teammate_head_px(20.0, 0.14), 20.0);
        assert_eq!(teammate_head_px(20.0, 0.5), 20.0);
        assert_eq!(teammate_head_px(20.0, 2.0), 48.0);
        assert_eq!(
            teammate_head_px(20.0, 4.0),
            2.0 * teammate_head_px(20.0, 2.0)
        );
        // A larger floor holds further in.
        assert_eq!(teammate_head_px(48.0, 1.5), 48.0);
        assert_eq!(teammate_head_px(48.0, 3.0), 72.0);
    }

    #[test]
    fn far_zoom_tags_hold_a_readable_size_once_the_map_would_shrink_them_below_it() {
        let near =
            compute_far_zoom_tag_sizing(42.0, 18.0, 0.20, 1.0, false).expect("sizing should exist");
        let far =
            compute_far_zoom_tag_sizing(42.0, 18.0, 0.10, 1.0, false).expect("sizing should exist");

        assert_close(near.font_height_world * 0.20, far.font_height_world * 0.10);
        assert_close(near.max_width_world * 0.20, far.max_width_world * 0.10);
    }

    #[test]
    fn far_out_tags_follow_the_label_size_in_proportion() {
        // A large territory at overview zoom, well past where tags stop shrinking.
        let (ww, hh, scale) = (500.0, 250.0, 0.16);
        let px = |tag_scale| {
            compute_far_zoom_tag_sizing(ww * scale, hh * scale, scale, tag_scale, false)
                .expect("a large territory has a far tag")
                .font_height_world
                * scale
        };
        for tag_scale in [0.7, 1.4, 1.8, 2.25] {
            assert_close(px(tag_scale), px(1.0) * tag_scale);
        }
        // A size the territory cannot hold stops at what it can.
        assert_close(px(4.0), hh * scale * 0.82);
    }

    #[test]
    fn a_larger_label_size_grows_a_narrow_far_tag_only_while_it_keeps_room_for_a_letter() {
        // A narrow territory, 32 px wide at this zoom.
        let (ww, hh, scale) = (200.0, 200.0, 0.16);
        let sizing = |tag_scale| {
            compute_far_zoom_tag_sizing(ww * scale, hh * scale, scale, tag_scale, false)
                .expect("the territory has a far tag")
        };
        let default = sizing(1.0);
        let mut previous = default.font_height_world;
        // Sizes whose tag is held here; far larger ones are map-sized at this zoom.
        for tag_scale in [1.1, 1.4, 1.8, 2.25] {
            let larger = sizing(tag_scale);
            assert!(larger.font_height_world + 1e-4 >= previous);
            assert!(larger.max_width_world >= 2.0 * larger.font_height_world * (1.0 - 1e-5));
            previous = larger.font_height_world;
        }
        assert!(sizing(1.1).font_height_world > default.font_height_world);
    }

    #[test]
    fn a_tag_keeps_its_size_where_far_zoom_tags_hand_over_to_map_sized_ones() {
        // The handover is at the top of the claim-label zoom range; the far tag there is the
        // size the static tag is just past it, at every label size whose static tag is drawn
        // there (the settings allow 0.6 to 4; below about 0.94 it is under the static tags'
        // smallest drawn size at this zoom).
        let scale = crate::claim_labels::CLAIM_LABEL_MAX_SCALE as f32;
        let (ww, hh) = (150.0, 100.0);
        let tag_world = compute_static_label_sizing(ww, hh)
            .expect("a large territory has a static tag")
            .tag_size;
        for tag_scale in [0.94, 1.0, 1.5, 2.0, 3.0, 4.0] {
            let far = compute_far_zoom_tag_sizing(ww * scale, hh * scale, scale, tag_scale, false)
                .expect("a large territory has a far tag");
            assert_close(far.font_height_world, tag_world * tag_scale);
        }
    }

    #[test]
    fn far_zoom_tags_never_shrink_on_screen_as_the_map_zooms_in() {
        let (ww, hh) = (150.0, 60.0);
        for tag_scale in [0.6, 1.0, 2.0, 4.0] {
            let mut previous = 0.0;
            for step in 10..=60 {
                let scale = step as f32 / 100.0;
                let Some(sizing) =
                    compute_far_zoom_tag_sizing(ww * scale, hh * scale, scale, tag_scale, false)
                else {
                    continue;
                };
                let px = sizing.font_height_world * scale;
                assert!(
                    px + 1e-4 >= previous,
                    "{px} after {previous} at {scale}, label size {tag_scale}"
                );
                previous = px;
            }
        }
    }

    #[test]
    fn far_zoom_tag_sizing_hides_impossible_boxes() {
        assert!(compute_far_zoom_tag_sizing(9.0, 18.0, 0.30, 1.0, false).is_none());
        assert!(compute_far_zoom_tag_sizing(42.0, 7.0, 0.30, 1.0, false).is_none());
    }

    #[test]
    fn far_zoom_tag_sizing_rejects_non_finite_tag_scale() {
        assert!(compute_far_zoom_tag_sizing(42.0, 18.0, 0.30, f32::NAN, false).is_none());
        assert!(compute_far_zoom_tag_sizing(42.0, 18.0, 0.30, f32::INFINITY, false).is_none());
    }

    #[test]
    fn far_zoom_tag_sizing_keeps_small_readable_boxes() {
        let sizing = compute_far_zoom_tag_sizing(18.0, 10.0, 0.30, 1.0, false)
            .expect("small readable territory should keep a tag");

        assert!(sizing.font_height_world * 0.30 >= 7.5);
        assert!(sizing.max_width_world * 0.30 >= 16.5);
        assert!(sizing.alpha > 0.0);
    }

    #[test]
    fn a_far_tag_that_does_not_fit_is_kept_whole_and_opaque_when_asked() {
        let scale = 0.30;
        // Too small for a tag, and small enough to fade and narrow one.
        for (sw, sh) in [(9.0, 18.0), (42.0, 7.0), (18.0, 10.0)] {
            let kept = compute_far_zoom_tag_sizing(sw, sh, scale, 1.0, true)
                .expect("an overflowing tag is kept");
            assert_eq!(kept.alpha, 1.0);
            assert_eq!(kept.max_width_world, f32::INFINITY);
            // The size it has in a territory that holds it, not one fitted to this one.
            assert_close(kept.font_height_world * scale, 12.0);
            assert_close(kept.fit_width_world * scale, (sw * 0.92).max(12.0 * 1.6));
        }
        let faded = compute_far_zoom_tag_sizing(18.0, 10.0, scale, 1.0, false)
            .expect("a small readable territory keeps its tag");
        assert!(faded.alpha < 1.0);
        assert!(faded.font_height_world * scale < 12.0);
    }

    #[test]
    fn a_far_tag_that_fits_is_the_same_whether_or_not_overflow_is_kept() {
        for (sw, sh, scale) in [(80.0, 40.0, 0.16), (60.0, 30.0, 0.30), (120.0, 60.0, 0.55)] {
            for tag_scale in [0.6, 1.0, 1.5, 2.0] {
                let fitted = compute_far_zoom_tag_sizing(sw, sh, scale, tag_scale, false)
                    .expect("the territory holds its tag");
                let kept = compute_far_zoom_tag_sizing(sw, sh, scale, tag_scale, true)
                    .expect("an overflowing tag is kept");
                assert_eq!(fitted.alpha, 1.0, "{sw}x{sh} at {scale}");
                assert_eq!(kept.alpha, 1.0);
                assert_close(kept.font_height_world, fitted.font_height_world);
                assert_close(kept.fit_width_world, fitted.fit_width_world);
                assert_close(fitted.fit_width_world, fitted.max_width_world);
            }
        }
    }

    #[test]
    fn far_zoom_tag_sizing_rejects_bad_input_even_when_overflow_is_kept() {
        assert!(compute_far_zoom_tag_sizing(42.0, 18.0, 0.30, f32::NAN, true).is_none());
        assert!(compute_far_zoom_tag_sizing(f32::NAN, 18.0, 0.30, 1.0, true).is_none());
        assert!(compute_far_zoom_tag_sizing(42.0, 18.0, 0.0, 1.0, true).is_none());
    }

    #[test]
    fn dynamic_sizing_still_hides_when_territory_is_too_small() {
        let sizing = compute_dynamic_label_sizing(20.0, 18.0, 1.0, 1.0, true);
        assert!(sizing.is_none());
        // Its sizes, for overflowing icons to be placed below, are those a visible one has.
        assert_eq!(
            compute_dynamic_label_sizing(200.0, 180.0, 1.0, 1.0, true),
            Some(dynamic_label_sizing(200.0, 1.0, true))
        );
    }

    #[test]
    fn resource_icon_label_lift_moves_labels_toward_upper_quadrant() {
        let row = |scale| ResourceRow::layout(110.0, 80.0, scale, false);
        assert_close(row(0.3).lift, 0.0);
        assert_close(row(0.4125).lift, 8.8);
        assert_close(row(0.5).lift, 17.6);
        assert_close(row(0.5).opacity, 0.0);
        assert_close(row(0.53).opacity, 0.5);
        assert_close(row(0.56).opacity, 1.0);
        assert_close(ResourceRow::layout(110.0, 80.0, 0.1, true).opacity, 1.0);
    }

    #[test]
    fn resource_icon_label_lift_is_capped_for_large_territories() {
        assert_close(ResourceRow::layout(220.0, 220.0, 1.0, false).lift, 26.0);
    }

    #[test]
    fn zoom_moves_tags_continuously_as_icons_and_details_appear() {
        let settings = crate::settings::tests::settings();
        for (w, h) in [(204.0, 150.0), (90.0, 60.0), (220.0, 54.0)] {
            let sizing = compute_static_label_sizing(w, h).unwrap();
            let offset = |scale| {
                let row = ResourceRow::layout(w, h, scale, false);
                let y = sizing.tag_y(0.0, scale, &settings, row.lift);
                let line = (sizing.tag_size * scale).max(12.0).min(h * scale);
                assert!((h * 0.5 + y) * scale >= line * 0.5 - 1e-4);
                y * scale
            };
            let mut last = offset(0.1);
            for step in 101..=800 {
                let current = offset(step as f32 / 1000.0);
                assert!((0.0..0.25).contains(&(last - current)));
                last = current;
            }
        }
    }

    #[test]
    fn resource_icon_center_prefers_lower_territory_band() {
        let center = compute_resource_icon_center_y_world(100.0, 120.0, 1.0, 145.0, 29.0)
            .expect("icon should fit");
        assert_close(center, 184.0);
    }

    #[test]
    fn resource_icon_center_hides_when_vertical_space_would_overlap_labels() {
        let center = compute_resource_icon_center_y_world(100.0, 70.0, 1.0, 260.0, 29.0);
        assert!(center.is_none());
    }

    #[test]
    fn a_kept_resource_icon_row_that_does_not_fit_hangs_below_the_labels() {
        // Below the labels, past the bottom edge (170) of a territory too short for it.
        assert_close(
            compute_overflowing_resource_icon_center_y_world(100.0, 70.0, 1.0, 260.0, 29.0),
            260.0,
        );
        // Shorter than the icon itself: still below the labels and clear of the top edge.
        assert_close(
            compute_overflowing_resource_icon_center_y_world(100.0, 20.0, 0.0, 90.0, 29.0),
            117.5,
        );
        // A row that fits is placed the same either way.
        assert_eq!(
            compute_resource_icon_center_y_world(100.0, 120.0, 1.0, 145.0, 29.0),
            Some(compute_overflowing_resource_icon_center_y_world(
                100.0, 120.0, 1.0, 145.0, 29.0
            ))
        );
    }

    #[test]
    fn territory_ornament_size_grows_with_territory_size() {
        let small = compute_territory_ornament_sizing(48.0, 48.0, 1.0, 1.0);
        let medium = compute_territory_ornament_sizing(120.0, 120.0, 1.0, 1.0);
        let large = compute_territory_ornament_sizing(260.0, 260.0, 1.0, 1.0);
        let wide = compute_territory_ornament_sizing(260.0, 260.0, 2.0, 1.0);
        let scaled = compute_territory_ornament_sizing(260.0, 260.0, 1.0, 1.5);

        assert_close(small.inset_world, 3.0);
        assert!(medium.corner_w_world > small.corner_w_world);
        assert!(medium.corner_h_world > small.corner_h_world);
        assert!(small.corner_w_world <= (48.0 - small.inset_world * 2.0) * 0.5);
        assert!(small.corner_h_world <= (48.0 - small.inset_world * 2.0) * 0.5);
        assert_close(large.corner_w_world, 69.3);
        assert_close(large.corner_h_world, 69.3);
        assert_close(wide.corner_w_world, 127.0);
        assert_close(wide.corner_h_world, 63.5);
        assert_close(scaled.corner_w_world, 103.95);
        assert_close(scaled.corner_h_world, 103.95);
    }

    #[test]
    fn territory_ornament_shrinks_wide_borders_to_fit_small_territories() {
        let wide = compute_territory_ornament_sizing(120.0, 120.0, 2.0, 1.0);
        let available = 120.0 - wide.inset_world * 2.0;

        assert!(wide.corner_w_world > 0.0);
        assert!(wide.corner_h_world > 0.0);
        assert!(wide.corner_w_world <= available * 0.5);
        assert!(wide.corner_h_world <= available * 0.5);
    }

    #[test]
    fn territory_ornament_tint_tracks_territory_color() {
        let tint = compute_territory_ornament_tint((64, 128, 224));
        let base_r = 64.0 / 255.0;
        let base_g = 128.0 / 255.0;
        let base_b = 224.0 / 255.0;

        assert!(tint[0] > base_r);
        assert!(tint[1] > base_g);
        assert!(tint[2] > base_b);
        assert!(tint[2] > tint[1]);
        assert!(tint[1] > tint[0]);
        assert_close(tint[3], 0.86);
    }
}
