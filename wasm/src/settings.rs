//! Renderer-facing settings and the invalidation matrix derived from them.

use crate::scene::Rebuild;

/// Colour scheme applied to territory name labels.
///
/// The serde representation is PascalCase (`"White"`, `"Guild"`, ...) and is
/// load-bearing: it is persisted in `localStorage` under `sequoia_settings_v2`.
/// Do not add `rename_all` here without a migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NameColor {
    White,  // rgba(220, 218, 210, 0.88) — current default
    Guild,  // per-territory guild color (brightened), same as tag line
    Gold,   // rgba(245, 197, 66, 0.88) — matches app accent
    Copper, // rgba(181, 103, 39, 0.88) — warm copper
    Muted,  // rgba(120, 116, 112, 0.78) — subtle/subdued
}

/// How connection lines are drawn; see [`crate::connections`].
///
/// Persisted in `localStorage` (`sequoia_settings_v2`) as PascalCase, like [`NameColor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConnectionStyle {
    /// Soft hairline bands: faint white, guild-tinted when bold. The original look.
    #[default]
    Classic,
    /// Solid white lines.
    White,
    /// Solid lines in the guild colour; edges between two guilds are split at the middle.
    Guild,
}

/// How headquarters are marked.
///
/// Persisted in `localStorage` (`sequoia_settings_v2`) as PascalCase, like [`NameColor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HqCrownStyle {
    /// A crown with the guild's name under it, at every zoom.
    #[default]
    NameBelow,
    /// A small crown above the territory's usual labels, at every zoom.
    Compact,
    /// The crown fills the territory when zoomed out, in place of its labels, and turns
    /// compact up close. The original look.
    Fill,
}

/// How a new capture's cooldown shows on its territory. The exact time left stays on the
/// countdown label and the hover card either way.
///
/// Persisted in `localStorage` (`sequoia_settings_v2`) as PascalCase, like [`NameColor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CooldownDisplay {
    /// A thin bar inside the bottom edge, as long as the time left.
    Bar,
    /// The fill runs red through amber to green as the cooldown passes and is the guild's
    /// again when it ends. Where the fill already shows Heat or a resource or defense
    /// highlight, the bar stays instead.
    #[default]
    Fill,
}

/// How a queued or entered territory's stage layer is drawn, inside the guild's own border.
///
/// Persisted in `localStorage` (`sequoia_settings_v2`) as PascalCase, like [`NameColor`].
/// A confirmed war keeps its solid red layer whatever this says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WarOutlineStyle {
    Dashed,
    #[default]
    Solid,
}

/// What colours a queued or entered territory's outline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WarOutlineColor {
    /// The stage's own colour throughout.
    #[default]
    Stage,
    /// Brightens the stage colour over the last [`WAR_OUTLINE_URGENCY_SECS`] before the stage
    /// is due, and stays bright once due until the backend advances the stage.
    Urgency,
}

/// Seconds before the expected start over which the urgency colour warms.
pub const WAR_OUTLINE_URGENCY_SECS: f32 = 180.0;
pub const WAR_OUTLINE_WIDTH_MIN: f32 = 0.5;
pub const WAR_OUTLINE_WIDTH_MAX: f32 = 2.0;
pub const WAR_OUTLINE_OPACITY_MIN: f32 = 0.3;
pub const WAR_OUTLINE_OPACITY_MAX: f32 = 1.0;
const DEFAULT_WAR_OUTLINE_OPACITY: f32 = 0.88;

/// The outline of territories at a war stage. Persisted as one object; every field falls
/// back to its default on its own.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WarOutline {
    pub style: WarOutlineStyle,
    pub color: WarOutlineColor,
    /// Lights the share of a queued territory's outline its queue timer has left, when the
    /// backend knows when the timer started.
    pub progress: bool,
    /// Multiplies the outline's width.
    pub width: f32,
    pub opacity: f32,
}

impl Default for WarOutline {
    fn default() -> Self {
        Self {
            style: WarOutlineStyle::Solid,
            color: WarOutlineColor::Stage,
            progress: true,
            width: 1.0,
            opacity: DEFAULT_WAR_OUTLINE_OPACITY,
        }
    }
}

impl WarOutline {
    /// With width and opacity inside the ranges the controls offer.
    pub fn clamped(self) -> Self {
        let default = Self::default();
        let clamp = |value: f32, min: f32, max: f32, fallback: f32| {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        Self {
            width: clamp(
                self.width,
                WAR_OUTLINE_WIDTH_MIN,
                WAR_OUTLINE_WIDTH_MAX,
                default.width,
            ),
            opacity: clamp(
                self.opacity,
                WAR_OUTLINE_OPACITY_MIN,
                WAR_OUTLINE_OPACITY_MAX,
                default.opacity,
            ),
            ..self
        }
    }

    /// Whether the outline changes as time passes, so the map has to keep redrawing.
    pub fn moves(self) -> bool {
        self.progress || self.color == WarOutlineColor::Urgency
    }
}

/// Smallest and largest crown size multiplier the setting allows.
pub const HQ_CROWN_SCALE_MIN: f32 = 0.6;
pub const HQ_CROWN_SCALE_MAX: f32 = 1.6;

/// How the map is drawn: every display option a host can set. Hosts rebuild this whenever
/// one of their settings changes; [`RenderSettings::invalidates`] decides what that costs.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderSettings {
    // Territory fills and borders.
    pub thick_cooldown_borders: bool,
    /// Draws every territory as if its cooldown had expired.
    pub suppress_cooldown_visuals: bool,
    pub cooldown_display: CooldownDisplay,
    /// Whether a cooling fill pulses gently over its final seconds: the host's call, made for
    /// live time without reduced motion. Like the display choice, the shader reads it from
    /// the frame's uniforms, so neither rebuilds a layer.
    pub cooldown_pulse: bool,
    pub resource_highlight: bool,
    /// Base fill alpha of resource-highlighted territories, before hover and selection.
    pub resource_highlight_opacity: f32,
    pub defense_highlight: bool,
    /// Added to every territory fill alpha.
    pub fill_alpha_boost: f32,
    /// The resting guild fill's opacity, 0 to 1, the overlay as it has always been drawn at
    /// [`DEFAULT_TERRITORY_OPACITY`] (see [`RenderSettings::territory_fill`]). Read from the
    /// frame's uniforms, so changing it rebuilds no layer.
    pub territory_opacity: f32,

    // Connection lines.
    pub show_connections: bool,
    pub connection_style: ConnectionStyle,
    /// Classic: guild-tinted, stronger and wider. Solid: twice as wide.
    pub bold_connections: bool,
    /// Classic only: multiplies the classic opacities.
    pub connection_opacity_scale: f32,
    /// Solid styles only: their opacity, 0 to 1.
    pub connection_solid_opacity: f32,
    /// Multiplies the line width.
    pub connection_thickness_scale: f32,
    /// Classic connections fade in between these two viewport scales.
    pub connection_zoom_fade: (f32, f32),

    // Static labels: guild tags, territory names and claim labels.
    pub show_names: bool,
    pub abbreviate_names: bool,
    pub show_claim_labels: bool,
    pub show_far_zoom_territory_tags: bool,
    pub name_color: NameColor,
    pub tag_color: NameColor,
    pub readable_font: bool,

    // Timers and icons.
    pub show_countdown: bool,
    pub granular_map_time: bool,
    pub compound_map_time: bool,
    pub show_resource_icons: bool,
    pub show_territory_ornaments: bool,
    /// Guild tags and resource icons that do not fit their territory are drawn whole and
    /// opaque, past its edges, instead of being shortened, faded or left out. What fits is
    /// drawn as without it, and tags and icons still follow their own settings.
    pub show_overflowing_tags_and_icons: bool,

    // Headquarters.
    pub hq_crown_style: HqCrownStyle,
    /// Multiplies the crown's preferred size; it still never outgrows its territory.
    pub hq_crown_scale: f32,

    pub war_outline: WarOutline,

    pub label_scales: LabelScales,
}

/// Faintest base alpha of resource-highlighted territories the slider allows.
pub const RESOURCE_HIGHLIGHT_OPACITY_MIN: f32 = 0.15;
/// Firmest base alpha; hover, selection and the far-zoom boost still add to it.
pub const RESOURCE_HIGHLIGHT_OPACITY_MAX: f32 = 0.90;
/// Initial base alpha, a little firmer than the 0.34 used before the slider existed.
pub const DEFAULT_RESOURCE_HIGHLIGHT_OPACITY: f32 = 0.45;
/// Defense tiers keep the fixed overlay alpha.
const DEFENSE_HIGHLIGHT_OPACITY: f32 = 0.34;
/// The resting guild fill's alpha at close zoom.
pub const GUILD_FILL_ALPHA: f32 = 0.26;
/// The overlay as it has always been drawn.
pub const DEFAULT_TERRITORY_OPACITY: f32 = GUILD_FILL_ALPHA;

/// User label size multipliers. Each group is multiplied by the master scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelScales {
    pub master: f32,
    pub static_tag: f32,
    pub static_name: f32,
    pub dynamic: f32,
    pub icons: f32,
}

impl LabelScales {
    pub fn static_tag(&self) -> f32 {
        self.effective(self.static_tag)
    }

    pub fn static_name(&self) -> f32 {
        self.effective(self.static_name)
    }

    pub fn dynamic(&self) -> f32 {
        self.effective(self.dynamic)
    }

    pub fn icons(&self) -> f32 {
        self.effective(self.icons)
    }

    fn effective(&self, group: f32) -> f32 {
        let master = if self.master.is_finite() {
            self.master
        } else {
            1.0
        };
        let group = if group.is_finite() { group } else { 1.0 };
        (master * group).clamp(0.5, 4.0)
    }
}

impl RenderSettings {
    /// Base fill alpha of a territory carrying a resource or defense overlay.
    pub fn overlay_fill_alpha(&self) -> f32 {
        if self.defense_highlight || !self.resource_highlight {
            return DEFENSE_HIGHLIGHT_OPACITY;
        }
        if self.resource_highlight_opacity.is_finite() {
            self.resource_highlight_opacity.clamp(
                RESOURCE_HIGHLIGHT_OPACITY_MIN,
                RESOURCE_HIGHLIGHT_OPACITY_MAX,
            )
        } else {
            DEFAULT_RESOURCE_HIGHLIGHT_OPACITY
        }
    }

    /// The territory opacity clamped to 0 to 1.
    pub fn territory_opacity(&self) -> f32 {
        if self.territory_opacity.is_finite() {
            self.territory_opacity.clamp(0.0, 1.0)
        } else {
            DEFAULT_TERRITORY_OPACITY
        }
    }

    /// How the territory opacity applies to the resting guild fill and border, as
    /// `(fade, solid)`. Below the default, `fade` scales them toward nothing; above it,
    /// `solid` takes them toward fully opaque, reached at 1. At the default they are `(1, 0)`,
    /// the overlay as it has always been drawn. Hover and selection, war stages, HQ brackets,
    /// resource and defense overlays and labels keep their own strength. With resources or
    /// defense highlighted the fill only fades, so the highlighted territories still stand
    /// out.
    pub fn territory_fill(&self) -> (f32, f32) {
        let opacity = self.territory_opacity();
        let solid = if self.resource_highlight || self.defense_highlight {
            0.0
        } else {
            ((opacity - DEFAULT_TERRITORY_OPACITY) / (1.0 - DEFAULT_TERRITORY_OPACITY)).max(0.0)
        };
        ((opacity / DEFAULT_TERRITORY_OPACITY).min(1.0), solid)
    }

    /// Whether cooling territories show [`CooldownDisplay::Fill`]: chosen, and the fill is
    /// not already showing Heat (`heat`) or a resource or defense highlight.
    pub fn cooldown_fill(&self, heat: bool) -> bool {
        self.cooldown_display == CooldownDisplay::Fill
            && !heat
            && !self.resource_highlight
            && !self.defense_highlight
    }

    /// The cached outputs that changing from `previous` to `self` makes stale.
    pub fn invalidates(&self, previous: &Self) -> Rebuild {
        let territory_style = self.thick_cooldown_borders != previous.thick_cooldown_borders
            || self.suppress_cooldown_visuals != previous.suppress_cooldown_visuals
            || self.resource_highlight != previous.resource_highlight
            || self.resource_highlight_opacity != previous.resource_highlight_opacity
            || self.defense_highlight != previous.defense_highlight
            || self.fill_alpha_boost != previous.fill_alpha_boost
            || self.war_outline != previous.war_outline;
        let connection_style = self.show_connections != previous.show_connections
            || self.connection_style != previous.connection_style
            || self.bold_connections != previous.bold_connections
            || self.connection_opacity_scale != previous.connection_opacity_scale
            || self.connection_solid_opacity != previous.connection_solid_opacity
            || self.connection_thickness_scale != previous.connection_thickness_scale
            || self.connection_zoom_fade != previous.connection_zoom_fade;
        // Static text only.
        let tag_style = self.abbreviate_names != previous.abbreviate_names
            || self.show_claim_labels != previous.show_claim_labels
            || self.show_far_zoom_territory_tags != previous.show_far_zoom_territory_tags
            || self.name_color != previous.name_color
            || self.tag_color != previous.tag_color;
        // Territory names push timers and icons down.
        let names = self.show_names != previous.show_names;
        let font = self.readable_font != previous.readable_font;
        let timers = self.show_countdown != previous.show_countdown
            || self.granular_map_time != previous.granular_map_time
            || self.compound_map_time != previous.compound_map_time;
        // Resource icons lift every label above them, and keeping ones that do not fit shows
        // more of them, along with whole tags.
        let resource_icons = self.show_resource_icons != previous.show_resource_icons
            || self.show_overflowing_tags_and_icons != previous.show_overflowing_tags_and_icons;
        let ornaments = self.show_territory_ornaments != previous.show_territory_ornaments;
        // The crown moves every label of its territory.
        let hq = self.hq_crown_style != previous.hq_crown_style
            || self.hq_crown_scale != previous.hq_crown_scale;
        let (scales, previous_scales) = (&self.label_scales, &previous.label_scales);
        let static_scale = scales.master != previous_scales.master
            || scales.static_tag != previous_scales.static_tag
            || scales.static_name != previous_scales.static_name;
        let dynamic_scale = scales.dynamic != previous_scales.dynamic;
        let icon_scale = scales.icons != previous_scales.icons;

        Rebuild {
            territories: territory_style,
            connections: connection_style,
            static_labels: tag_style || names || font || resource_icons || static_scale || hq,
            dynamic_labels: names
                || font
                || timers
                || resource_icons
                || static_scale
                || dynamic_scale
                || hq,
            icons: names
                || timers
                || resource_icons
                || ornaments
                || static_scale
                || dynamic_scale
                || icon_scale
                || hq,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        CooldownDisplay, DEFAULT_RESOURCE_HIGHLIGHT_OPACITY, DEFAULT_TERRITORY_OPACITY,
        LabelScales, NameColor, RESOURCE_HIGHLIGHT_OPACITY_MAX, RESOURCE_HIGHLIGHT_OPACITY_MIN,
        RenderSettings,
    };
    use crate::scene::Rebuild;

    pub(crate) fn settings() -> RenderSettings {
        RenderSettings {
            thick_cooldown_borders: true,
            suppress_cooldown_visuals: false,
            cooldown_display: CooldownDisplay::Bar,
            cooldown_pulse: false,
            resource_highlight: false,
            resource_highlight_opacity: DEFAULT_RESOURCE_HIGHLIGHT_OPACITY,
            defense_highlight: false,
            fill_alpha_boost: 0.0,
            territory_opacity: DEFAULT_TERRITORY_OPACITY,
            show_connections: true,
            connection_style: super::ConnectionStyle::Classic,
            bold_connections: false,
            connection_opacity_scale: 1.0,
            connection_solid_opacity: 1.0,
            connection_thickness_scale: 1.0,
            connection_zoom_fade: (0.15, 0.45),
            show_names: false,
            abbreviate_names: true,
            show_claim_labels: false,
            show_far_zoom_territory_tags: true,
            name_color: NameColor::Guild,
            tag_color: NameColor::Guild,
            readable_font: false,
            show_countdown: false,
            granular_map_time: false,
            compound_map_time: true,
            show_resource_icons: true,
            show_territory_ornaments: false,
            show_overflowing_tags_and_icons: false,
            hq_crown_style: super::HqCrownStyle::NameBelow,
            hq_crown_scale: 1.0,
            war_outline: super::WarOutline::default(),
            label_scales: LabelScales {
                master: 1.0,
                static_tag: 1.0,
                static_name: 1.0,
                dynamic: 1.0,
                icons: 1.0,
            },
        }
    }

    fn after(change: impl FnOnce(&mut RenderSettings)) -> Rebuild {
        let mut next = settings();
        change(&mut next);
        next.invalidates(&settings())
    }

    #[test]
    fn unchanged_settings_invalidate_nothing() {
        assert_eq!(settings().invalidates(&settings()), Rebuild::NONE);
    }

    #[test]
    fn the_cooldown_display_and_pulse_rebuild_no_layer() {
        assert_eq!(
            after(|s| s.cooldown_display = CooldownDisplay::Fill),
            Rebuild::NONE
        );
        assert_eq!(after(|s| s.cooldown_pulse = true), Rebuild::NONE);
    }

    #[test]
    fn territory_opacity_rebuilds_no_layer_and_fades_or_firms_the_fill() {
        assert_eq!(after(|s| s.territory_opacity = 0.3), Rebuild::NONE);
        let fill = |value| {
            RenderSettings {
                territory_opacity: value,
                ..settings()
            }
            .territory_fill()
        };
        assert_eq!(settings().territory_fill(), (1.0, 0.0));
        assert_eq!(fill(DEFAULT_TERRITORY_OPACITY / 2.0), (0.5, 0.0));
        assert_eq!(fill(0.0), (0.0, 0.0));
        assert_eq!(fill(-1.0), (0.0, 0.0));
        assert_eq!(fill(1.0), (1.0, 1.0));
        assert_eq!(fill(4.0), (1.0, 1.0));
        let (fade, solid) = fill(0.63);
        assert_eq!(fade, 1.0);
        assert!((solid - 0.5).abs() < 1e-6);
        assert_eq!(fill(f32::NAN), (1.0, 0.0));

        let highlighted = |resource_highlight, defense_highlight, value| {
            RenderSettings {
                resource_highlight,
                defense_highlight,
                territory_opacity: value,
                ..settings()
            }
            .territory_fill()
        };
        assert_eq!(highlighted(true, false, 1.0), (1.0, 0.0));
        assert_eq!(highlighted(false, true, 1.0), (1.0, 0.0));
        assert_eq!(highlighted(true, false, 0.13), (0.5, 0.0));
    }

    #[test]
    fn the_cooldown_fill_gives_way_to_fills_that_carry_data() {
        let fill = RenderSettings {
            cooldown_display: CooldownDisplay::Fill,
            ..settings()
        };
        assert!(fill.cooldown_fill(false));
        assert!(!fill.cooldown_fill(true));
        assert!(
            !RenderSettings {
                resource_highlight: true,
                ..fill.clone()
            }
            .cooldown_fill(false)
        );
        assert!(
            !RenderSettings {
                defense_highlight: true,
                ..fill.clone()
            }
            .cooldown_fill(false)
        );
        assert!(!settings().cooldown_fill(false));
    }

    #[test]
    fn the_cooldown_display_is_saved_by_name_and_defaults_to_the_fill() {
        assert_eq!(
            serde_json::to_string(&CooldownDisplay::Fill).unwrap(),
            "\"Fill\""
        );
        assert_eq!(
            serde_json::from_str::<CooldownDisplay>("\"Bar\"").unwrap(),
            CooldownDisplay::Bar
        );
        assert_eq!(CooldownDisplay::default(), CooldownDisplay::Fill);
    }

    #[test]
    fn territory_and_connection_styles_stay_in_their_own_buffers() {
        assert_eq!(
            after(|s| s.defense_highlight = true),
            Rebuild {
                territories: true,
                ..Rebuild::NONE
            }
        );
        assert_eq!(
            after(|s| s.resource_highlight_opacity = 0.8),
            Rebuild {
                territories: true,
                ..Rebuild::NONE
            }
        );
        assert_eq!(
            after(|s| s.war_outline.progress = !s.war_outline.progress),
            Rebuild {
                territories: true,
                ..Rebuild::NONE
            }
        );
        let connections_only = Rebuild {
            connections: true,
            ..Rebuild::NONE
        };
        assert_eq!(
            after(|s| s.connection_zoom_fade = (0.1, 0.3)),
            connections_only
        );
        assert_eq!(
            after(|s| s.connection_style = super::ConnectionStyle::Guild),
            connections_only
        );
        assert_eq!(
            after(|s| s.connection_solid_opacity = 0.5),
            connections_only
        );
    }

    #[test]
    fn label_settings_reach_exactly_the_layouts_that_read_them() {
        let tags_only = Rebuild {
            static_labels: true,
            ..Rebuild::NONE
        };
        assert_eq!(after(|s| s.tag_color = NameColor::Gold), tags_only);
        assert_eq!(after(|s| s.abbreviate_names = false), tags_only);

        // Timers move icons but never the static tags.
        assert_eq!(
            after(|s| s.show_countdown = true),
            Rebuild {
                dynamic_labels: true,
                icons: true,
                ..Rebuild::NONE
            }
        );
        // A new font changes glyph metrics, not icon placement.
        assert_eq!(
            after(|s| s.readable_font = true),
            Rebuild {
                static_labels: true,
                dynamic_labels: true,
                ..Rebuild::NONE
            }
        );
        // Names, resource icons, overflowing tags and icons, static scales and the HQ crown
        // shift every label layer.
        for change in [
            (|s: &mut RenderSettings| s.show_names = true) as fn(&mut RenderSettings),
            |s| s.show_resource_icons = false,
            |s| s.show_overflowing_tags_and_icons = true,
            |s| s.label_scales.master = 1.5,
            |s| s.hq_crown_style = super::HqCrownStyle::Fill,
            |s| s.hq_crown_scale = 1.3,
        ] {
            assert_eq!(
                after(change),
                Rebuild {
                    static_labels: true,
                    dynamic_labels: true,
                    icons: true,
                    ..Rebuild::NONE
                }
            );
        }
        assert_eq!(
            after(|s| s.label_scales.icons = 1.4),
            Rebuild {
                icons: true,
                ..Rebuild::NONE
            }
        );
    }

    #[test]
    fn resource_highlight_opacity_only_drives_resource_overlays() {
        let mut resources = settings();
        resources.resource_highlight = true;
        resources.resource_highlight_opacity = 0.8;
        assert_eq!(resources.overlay_fill_alpha(), 0.8);
        resources.resource_highlight_opacity = 5.0;
        assert_eq!(
            resources.overlay_fill_alpha(),
            RESOURCE_HIGHLIGHT_OPACITY_MAX
        );
        resources.resource_highlight_opacity = 0.0;
        assert_eq!(
            resources.overlay_fill_alpha(),
            RESOURCE_HIGHLIGHT_OPACITY_MIN
        );
        resources.resource_highlight_opacity = f32::NAN;
        assert_eq!(
            resources.overlay_fill_alpha(),
            DEFAULT_RESOURCE_HIGHLIGHT_OPACITY
        );

        // Defense tiers keep their fixed fill whatever the slider says.
        let mut defense = settings();
        defense.defense_highlight = true;
        defense.resource_highlight_opacity = 0.8;
        assert_eq!(defense.overlay_fill_alpha(), 0.34);
    }

    #[test]
    fn effective_label_scales_are_clamped_and_ignore_garbage() {
        let scales = LabelScales {
            master: 2.0,
            static_tag: 3.0,
            static_name: f32::NAN,
            dynamic: 0.1,
            icons: 1.0,
        };
        assert_eq!(scales.static_tag(), 4.0);
        assert_eq!(scales.static_name(), 2.0);
        assert_eq!(scales.dynamic(), 0.5);
        assert_eq!(scales.icons(), 2.0);
    }

    #[test]
    fn hq_crown_style_is_persisted_as_pascal_case_and_defaults_to_name_below() {
        use super::HqCrownStyle;
        assert_eq!(HqCrownStyle::default(), HqCrownStyle::NameBelow);
        for (value, expected) in [
            (HqCrownStyle::NameBelow, "\"NameBelow\""),
            (HqCrownStyle::Compact, "\"Compact\""),
            (HqCrownStyle::Fill, "\"Fill\""),
        ] {
            assert_eq!(serde_json::to_string(&value).expect("serialize"), expected);
            let decoded: HqCrownStyle = serde_json::from_str(expected).expect("deserialize");
            assert_eq!(decoded, value);
        }
    }

    #[test]
    fn war_outline_defaults_to_solid_progress_and_survives_partial_or_bad_saves() {
        use super::{WarOutline, WarOutlineColor, WarOutlineStyle};
        let default = WarOutline::default();
        assert_eq!(
            (
                default.style,
                default.color,
                default.progress,
                default.width
            ),
            (WarOutlineStyle::Solid, WarOutlineColor::Stage, true, 1.0)
        );
        assert!(default.moves());

        let saved = serde_json::to_string(&WarOutline {
            style: WarOutlineStyle::Solid,
            color: WarOutlineColor::Urgency,
            progress: true,
            width: 1.5,
            opacity: 0.6,
        })
        .expect("serialize");
        assert_eq!(
            saved,
            r#"{"style":"Solid","color":"Urgency","progress":true,"width":1.5,"opacity":0.6}"#
        );

        let partial: WarOutline = serde_json::from_str(r#"{"style":"Dashed"}"#).expect("partial");
        assert_eq!(
            partial,
            WarOutline {
                style: WarOutlineStyle::Dashed,
                ..default
            }
        );

        let wild = WarOutline {
            width: 9.0,
            opacity: f32::NAN,
            ..default
        }
        .clamped();
        assert_eq!((wild.width, wild.opacity), (2.0, default.opacity));
    }

    /// The persisted form is PascalCase; users have settings saved against it.
    #[test]
    fn name_color_serde_representation_is_pascal_case() {
        for (value, expected) in [
            (NameColor::White, "\"White\""),
            (NameColor::Guild, "\"Guild\""),
            (NameColor::Gold, "\"Gold\""),
            (NameColor::Copper, "\"Copper\""),
            (NameColor::Muted, "\"Muted\""),
        ] {
            let encoded = serde_json::to_string(&value).expect("serialize");
            assert_eq!(encoded, expected);
            let decoded: NameColor = serde_json::from_str(expected).expect("deserialize");
            assert_eq!(decoded, value);
        }
    }
}
