use std::collections::{BTreeMap, HashMap};

use crate::territory::ClientTerritoryMap;
use crate::viewport::Viewport;

pub const CLAIM_LABEL_MIN_SCALE: f64 = 0.10;
pub const CLAIM_LABEL_MAX_SCALE: f64 = 0.60;
pub const CLAIM_LABEL_FULL_NAME_MIN_SCALE: f64 = 0.14;
pub const CLAIM_LABEL_MIN_TERRITORIES: usize = 4;
pub const CLAIM_LABEL_MIN_SCREEN_WIDTH: f32 = 56.0;
pub const CLAIM_LABEL_MIN_SCREEN_HEIGHT: f32 = 28.0;
pub const CLAIM_LABEL_MAX_WIDTH_FRACTION: f32 = 0.88;
pub const CLAIM_LABEL_FONT_MIN_WORLD: f32 = 32.0;
pub const CLAIM_LABEL_FONT_MAX_WORLD: f32 = 180.0;
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub const CLAIM_LABEL_LETTER_SPACING_EM: f32 = 0.065;

const CLAIM_LABEL_BOUNDS_INSET_PX: f32 = 6.0;
const CLAIM_LABEL_COLLISION_TOLERANCE_PX: f32 = 4.0;
const CLAIM_CLUSTER_GAP_WORLD: f32 = 24.0;
const CLAIM_COMPACT_LABEL_MIN_SCREEN_WIDTH: f32 = 24.0;
const CLAIM_COMPACT_LABEL_MIN_SCREEN_HEIGHT: f32 = 20.0;
const CLAIM_COMPACT_LABEL_MAX_TERRITORIES: usize = 2;
const CLAIM_COMPACT_LABEL_MAX_WIDTH_FRACTION: f32 = 0.78;
const CLAIM_COMPACT_LABEL_FONT_MIN_WORLD: f32 = 18.0;
const CLAIM_COMPACT_LABEL_FONT_MAX_WORLD: f32 = 42.0;
const CLAIM_COMPACT_LABEL_BOUNDS_INSET_PX: f32 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    fn area(self) -> f32 {
        self.width() * self.height()
    }

    fn center(self) -> [f32; 2] {
        [
            (self.left + self.right) * 0.5,
            (self.top + self.bottom) * 0.5,
        ]
    }

    fn inset(self, amount: f32) -> Option<Self> {
        let inset = amount.max(0.0);
        let inset_rect = Self {
            left: self.left + inset,
            top: self.top + inset,
            right: self.right - inset,
            bottom: self.bottom - inset,
        };
        if inset_rect.width() <= 0.0 || inset_rect.height() <= 0.0 {
            None
        } else {
            Some(inset_rect)
        }
    }

    fn contains_rect(self, other: Self) -> bool {
        other.left >= self.left
            && other.top >= self.top
            && other.right <= self.right
            && other.bottom <= self.bottom
    }

    fn overlaps_more_than(self, other: Self, tolerance: f32) -> bool {
        let overlap_x = (self.right.min(other.right) - self.left.max(other.left)).max(0.0);
        let overlap_y = (self.bottom.min(other.bottom) - self.top.max(other.top)).max(0.0);
        overlap_x > tolerance && overlap_y > tolerance
    }

    fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }

    pub fn from_center_size(center: [f32; 2], width: f32, height: f32) -> Self {
        let half_w = width * 0.5;
        let half_h = height * 0.5;
        Self {
            left: center[0] - half_w,
            top: center[1] - half_h,
            right: center[0] + half_w,
            bottom: center[1] + half_h,
        }
    }

    fn to_screen(self, vp: &Viewport) -> Self {
        let (left, top) = vp.world_to_screen(self.left as f64, self.top as f64);
        let (right, bottom) = vp.world_to_screen(self.right as f64, self.bottom as f64);
        Self {
            left: left as f32,
            top: top as f32,
            right: right as f32,
            bottom: bottom as f32,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimCluster {
    pub guild_name: String,
    pub guild_prefix: String,
    pub guild_color: (u8, u8, u8),
    pub territory_count: usize,
    pub bounds_world: Rect,
    pub centroid_world: [f32; 2],
    territories: Vec<Rect>,
    pub headquarters: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaimLabelCandidate {
    pub text: String,
    pub guild_color: (u8, u8, u8),
    pub territory_count: usize,
    pub center_world: [f32; 2],
    pub font_height_world: f32,
    pub max_width_world: f32,
    pub text_bounds_world: Rect,
    pub text_bounds_screen: Rect,
}

#[derive(Clone, Debug)]
struct TerritoryNode<'a> {
    territory_name: &'a str,
    neighbors: Vec<&'a str>,
    headquarters: bool,
    guild_name: String,
    guild_prefix: String,
    guild_color: (u8, u8, u8),
    bounds_world: Rect,
}

pub fn claim_label_zoom_active(scale: f64) -> bool {
    (CLAIM_LABEL_MIN_SCALE..=CLAIM_LABEL_MAX_SCALE).contains(&scale)
}

pub fn build_claim_clusters(territories: &ClientTerritoryMap) -> Vec<ClaimCluster> {
    // A trade route can be reported from either end. Keep neutral territories in
    // the graph too, since they can be the single gap between two holdings.
    let mut routes: HashMap<&str, Vec<&str>> = HashMap::new();
    for (name, ct) in territories {
        for other in &ct.territory.connections {
            if territories.contains_key(other) {
                routes.entry(name).or_default().push(other);
                routes.entry(other).or_default().push(name);
            }
        }
    }
    let has_routes = !routes.is_empty();
    let mut by_guild: BTreeMap<String, Vec<TerritoryNode>> = BTreeMap::new();
    for (territory_name, ct) in territories {
        let guild = &ct.territory.guild;
        if guild.uuid == "__neutral__" {
            continue;
        }
        let guild_key = if guild.uuid.trim().is_empty() {
            guild.name.clone()
        } else {
            guild.uuid.clone()
        };
        let location = &ct.territory.location;
        by_guild.entry(guild_key).or_default().push(TerritoryNode {
            territory_name,
            neighbors: routes.remove(territory_name.as_str()).unwrap_or_default(),
            headquarters: ct.territory.runtime.as_ref().and_then(|r| r.headquarters) == Some(true),
            guild_name: guild.name.clone(),
            guild_prefix: guild.prefix.clone(),
            guild_color: ct.guild_color,
            bounds_world: Rect {
                left: location.left() as f32,
                top: location.top() as f32,
                right: location.right() as f32,
                bottom: location.bottom() as f32,
            },
        });
    }

    let mut clusters = Vec::new();
    for mut nodes in by_guild.into_values() {
        nodes.sort_by_key(|node| node.territory_name);
        let components = connected_components(nodes.len(), |idx, next| {
            let (a, b) = (&nodes[idx], &nodes[next]);
            // Older snapshots can lack routes altogether.
            if !has_routes {
                return rectangles_share_claim_edge(a.bounds_world, b.bounds_world);
            }
            // Only owned nodes extend a component. A shared neighbor bridges a
            // gap for the label, but never contributes its size or position.
            a.neighbors.contains(&b.territory_name)
                || a.neighbors.iter().any(|name| b.neighbors.contains(name))
        });
        for component in components {
            clusters.push(build_cluster(&nodes, &component));
        }
    }

    clusters.sort_by(|a, b| {
        a.guild_name
            .cmp(&b.guild_name)
            .then_with(|| a.bounds_world.left.total_cmp(&b.bounds_world.left))
            .then_with(|| a.bounds_world.top.total_cmp(&b.bounds_world.top))
            .then_with(|| a.territory_count.cmp(&b.territory_count))
    });
    clusters
}

fn connected_components<F>(len: usize, are_connected: F) -> Vec<Vec<usize>>
where
    F: Fn(usize, usize) -> bool,
{
    let mut components = Vec::new();
    let mut visited = vec![false; len];
    for start in 0..len {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut stack = vec![start];
        let mut component = Vec::new();
        while let Some(idx) = stack.pop() {
            component.push(idx);
            for (next, seen) in visited.iter_mut().enumerate() {
                if *seen || !are_connected(idx, next) {
                    continue;
                }
                *seen = true;
                stack.push(next);
            }
        }
        components.push(component);
    }
    components
}

pub fn select_claim_label_candidates<F>(
    clusters: &[ClaimCluster],
    vp: &Viewport,
    viewport_screen_bounds: Rect,
    crowns: &[Rect],
    line_height_units: f32,
    measure_units: F,
) -> Vec<ClaimLabelCandidate>
where
    F: Fn(&str) -> f32,
{
    if !claim_label_zoom_active(vp.scale) || line_height_units <= 0.0 {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut clusters_by_guild = BTreeMap::new();
    for cluster in clusters {
        clusters_by_guild
            .entry((
                cluster.guild_name.clone(),
                cluster.guild_prefix.clone(),
                cluster.guild_color,
            ))
            .or_insert_with(Vec::new)
            .push(cluster);
    }

    for guild_clusters in clusters_by_guild.into_values() {
        let before = candidates.len();
        candidates.extend(guild_clusters.iter().filter_map(|cluster| {
            claim_label_candidate_for_cluster(
                cluster,
                vp,
                viewport_screen_bounds,
                crowns,
                line_height_units,
                &measure_units,
            )
        }));

        if candidates.len() == before
            && let Some(candidate) = guild_clusters
                .into_iter()
                .filter_map(|cluster| {
                    compact_claim_label_candidate_for_cluster(
                        cluster,
                        vp,
                        viewport_screen_bounds,
                        crowns,
                        line_height_units,
                        &measure_units,
                    )
                })
                .max_by(|a, b| {
                    a.territory_count
                        .cmp(&b.territory_count)
                        .then_with(|| {
                            a.text_bounds_screen
                                .area()
                                .total_cmp(&b.text_bounds_screen.area())
                        })
                        .then_with(|| a.text.cmp(&b.text))
                })
        {
            candidates.push(candidate);
        }
    }

    candidates.sort_by(|a, b| {
        b.territory_count
            .cmp(&a.territory_count)
            .then_with(|| {
                b.text_bounds_screen
                    .area()
                    .total_cmp(&a.text_bounds_screen.area())
            })
            .then_with(|| a.text.cmp(&b.text))
    });

    let mut accepted = Vec::new();
    for candidate in candidates {
        let overlaps_existing = accepted.iter().any(|existing: &ClaimLabelCandidate| {
            existing.text_bounds_screen.overlaps_more_than(
                candidate.text_bounds_screen,
                CLAIM_LABEL_COLLISION_TOLERANCE_PX,
            )
        });
        if !overlaps_existing {
            accepted.push(candidate);
        }
    }
    accepted
}

fn claim_label_candidate_for_cluster<F>(
    cluster: &ClaimCluster,
    vp: &Viewport,
    viewport_screen_bounds: Rect,
    crowns: &[Rect],
    line_height_units: f32,
    measure_units: &F,
) -> Option<ClaimLabelCandidate>
where
    F: Fn(&str) -> f32,
{
    if cluster.territory_count < CLAIM_LABEL_MIN_TERRITORIES {
        return None;
    }

    let cluster_screen_rect = cluster.bounds_world.to_screen(vp);
    if cluster_screen_rect.width() < CLAIM_LABEL_MIN_SCREEN_WIDTH
        || cluster_screen_rect.height() < CLAIM_LABEL_MIN_SCREEN_HEIGHT
    {
        return None;
    }

    let max_width_world = cluster.bounds_world.width() * CLAIM_LABEL_MAX_WIDTH_FRACTION;
    if max_width_world <= 0.0 {
        return None;
    }

    let font_height_world = claim_font_height_world(cluster.bounds_world);
    let prefix = cluster.guild_prefix.trim();
    let full_name = cluster.guild_name.trim();
    let fallback = if prefix.is_empty() { full_name } else { prefix };
    if fallback.is_empty() {
        return None;
    }

    let text = if vp.scale >= CLAIM_LABEL_FULL_NAME_MIN_SCALE
        && !full_name.is_empty()
        && full_name != fallback
        && text_fits_without_scaling(
            full_name,
            font_height_world,
            max_width_world,
            line_height_units,
            measure_units,
        ) {
        full_name
    } else {
        fallback
    };

    let (text_width_world, text_height_world) = fitted_text_box_world(
        text,
        font_height_world,
        max_width_world,
        line_height_units,
        measure_units,
    )?;

    let inset_world = CLAIM_LABEL_BOUNDS_INSET_PX / vp.scale.max(f64::EPSILON) as f32;
    let safe_bounds_world = cluster.bounds_world.inset(inset_world)?;
    let center_world = label_center(
        cluster,
        crowns,
        safe_bounds_world,
        text_width_world,
        text_height_world,
    )?;
    let text_bounds_world =
        Rect::from_center_size(center_world, text_width_world, text_height_world);
    let text_bounds_screen = text_bounds_world.to_screen(vp);
    let safe_bounds_screen = cluster_screen_rect.inset(CLAIM_LABEL_BOUNDS_INSET_PX)?;
    if !safe_bounds_screen.contains_rect(text_bounds_screen) {
        return None;
    }
    if !text_bounds_screen.intersects(viewport_screen_bounds) {
        return None;
    }

    Some(ClaimLabelCandidate {
        text: text.to_string(),
        guild_color: cluster.guild_color,
        territory_count: cluster.territory_count,
        center_world,
        font_height_world,
        max_width_world,
        text_bounds_world,
        text_bounds_screen,
    })
}

fn compact_claim_label_candidate_for_cluster<F>(
    cluster: &ClaimCluster,
    vp: &Viewport,
    viewport_screen_bounds: Rect,
    crowns: &[Rect],
    line_height_units: f32,
    measure_units: &F,
) -> Option<ClaimLabelCandidate>
where
    F: Fn(&str) -> f32,
{
    if cluster.territory_count > CLAIM_COMPACT_LABEL_MAX_TERRITORIES {
        return None;
    }

    let cluster_screen_rect = cluster.bounds_world.to_screen(vp);
    if cluster_screen_rect.width() < CLAIM_COMPACT_LABEL_MIN_SCREEN_WIDTH
        || cluster_screen_rect.height() < CLAIM_COMPACT_LABEL_MIN_SCREEN_HEIGHT
    {
        return None;
    }

    let text = cluster.guild_prefix.trim();
    let text = if text.is_empty() {
        cluster.guild_name.trim()
    } else {
        text
    };
    if text.is_empty() {
        return None;
    }

    let max_width_world = cluster.bounds_world.width() * CLAIM_COMPACT_LABEL_MAX_WIDTH_FRACTION;
    if max_width_world <= 0.0 {
        return None;
    }

    let font_height_world = compact_claim_font_height_world(cluster.bounds_world);
    let (text_width_world, text_height_world) = fitted_text_box_world(
        text,
        font_height_world,
        max_width_world,
        line_height_units,
        measure_units,
    )?;

    let inset_world = CLAIM_COMPACT_LABEL_BOUNDS_INSET_PX / vp.scale.max(f64::EPSILON) as f32;
    let safe_bounds_world = cluster.bounds_world.inset(inset_world)?;
    let center_world = label_center(
        cluster,
        crowns,
        safe_bounds_world,
        text_width_world,
        text_height_world,
    )?;
    let text_bounds_world =
        Rect::from_center_size(center_world, text_width_world, text_height_world);
    let text_bounds_screen = text_bounds_world.to_screen(vp);
    let safe_bounds_screen = cluster_screen_rect.inset(CLAIM_COMPACT_LABEL_BOUNDS_INSET_PX)?;
    if !safe_bounds_screen.contains_rect(text_bounds_screen) {
        return None;
    }
    if !text_bounds_screen.intersects(viewport_screen_bounds) {
        return None;
    }

    Some(ClaimLabelCandidate {
        text: text.to_string(),
        guild_color: cluster.guild_color,
        territory_count: cluster.territory_count,
        center_world,
        font_height_world,
        max_width_world,
        text_bounds_world,
        text_bounds_screen,
    })
}

fn build_cluster(nodes: &[TerritoryNode], component: &[usize]) -> ClaimCluster {
    let mut left = f32::INFINITY;
    let mut top = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::NEG_INFINITY;
    let mut area_sum = 0.0f32;
    let mut centroid_x = 0.0f32;
    let mut centroid_y = 0.0f32;

    for idx in component {
        let rect = nodes[*idx].bounds_world;
        left = left.min(rect.left);
        top = top.min(rect.top);
        right = right.max(rect.right);
        bottom = bottom.max(rect.bottom);
        let area = rect.area().max(1.0);
        let center = rect.center();
        area_sum += area;
        centroid_x += center[0] * area;
        centroid_y += center[1] * area;
    }

    let first = &nodes[component[0]];
    ClaimCluster {
        guild_name: first.guild_name.clone(),
        guild_prefix: first.guild_prefix.clone(),
        guild_color: first.guild_color,
        territory_count: component.len(),
        territories: component.iter().map(|&i| nodes[i].bounds_world).collect(),
        headquarters: component
            .iter()
            .find(|&&i| nodes[i].headquarters)
            .map(|&i| nodes[i].territory_name.to_owned()),
        bounds_world: Rect {
            left,
            top,
            right,
            bottom,
        },
        centroid_world: if area_sum > 0.0 {
            [centroid_x / area_sum, centroid_y / area_sum]
        } else {
            [(left + right) * 0.5, (top + bottom) * 0.5]
        },
    }
}

// Start at the area-weighted center. For hollow or bent claims, choose the
// nearest owned interior that fits the text and leaves the HQ crown clear.
fn label_center(
    cluster: &ClaimCluster,
    crowns: &[Rect],
    safe: Rect,
    width: f32,
    height: f32,
) -> Option<[f32; 2]> {
    let [x, y] = cluster.centroid_world;
    let left = safe.left + width * 0.5;
    let right = safe.right - width * 0.5;
    let top = safe.top + height * 0.5;
    let bottom = safe.bottom - height * 0.5;
    if left > right || top > bottom {
        return None;
    }
    let mut best = None;
    let mut distance = f32::INFINITY;
    for rect in &cluster.territories {
        let (x0, x1) = (left.max(rect.left), right.min(rect.right));
        let (y0, y1) = (top.max(rect.top), bottom.min(rect.bottom));
        if x0 > x1 || y0 > y1 {
            continue;
        }
        let cx = x.clamp(x0, x1);
        let cy = y.clamp(y0, y1);
        let mut consider = |center: [f32; 2]| {
            let d = (x - center[0]).powi(2) + (y - center[1]).powi(2);
            if d < distance
                && !crowns
                    .iter()
                    .any(|c| c.intersects(Rect::from_center_size(center, width, height)))
            {
                best = Some(center);
                distance = d;
            }
        };
        let bounds = Rect::from_center_size([cx, cy], width, height);
        if let Some(crown) = crowns.iter().find(|c| c.intersects(bounds)) {
            // Even a guild with only its HQ can have room below the crown.
            let clearance = height * 0.55;
            for dy in [crown.bottom + clearance, crown.top - clearance] {
                if (y0..=y1).contains(&dy) {
                    consider([cx, dy]);
                }
            }
        } else {
            consider([cx, cy]);
        }
    }
    best
}

fn claim_font_height_world(bounds_world: Rect) -> f32 {
    (bounds_world.height() * 0.60)
        .min(bounds_world.width() * 0.24)
        .clamp(CLAIM_LABEL_FONT_MIN_WORLD, CLAIM_LABEL_FONT_MAX_WORLD)
}

fn compact_claim_font_height_world(bounds_world: Rect) -> f32 {
    (bounds_world.height() * 0.26)
        .min(bounds_world.width() * 0.20)
        .clamp(
            CLAIM_COMPACT_LABEL_FONT_MIN_WORLD,
            CLAIM_COMPACT_LABEL_FONT_MAX_WORLD,
        )
}

fn text_fits_without_scaling<F>(
    text: &str,
    font_height_world: f32,
    max_width_world: f32,
    line_height_units: f32,
    measure_units: &F,
) -> bool
where
    F: Fn(&str) -> f32,
{
    let natural_width_world = measure_units(text) * (font_height_world / line_height_units);
    natural_width_world <= max_width_world
}

fn fitted_text_box_world<F>(
    text: &str,
    font_height_world: f32,
    max_width_world: f32,
    line_height_units: f32,
    measure_units: &F,
) -> Option<(f32, f32)>
where
    F: Fn(&str) -> f32,
{
    if text.is_empty()
        || font_height_world <= 0.0
        || max_width_world <= 0.0
        || line_height_units <= 0.0
    {
        return None;
    }
    let units = measure_units(text);
    if units <= 0.0 {
        return None;
    }
    let natural_scale = font_height_world / line_height_units;
    let natural_width_world = units * natural_scale;
    let fit_scale = if natural_width_world > max_width_world {
        (max_width_world / natural_width_world).clamp(0.2, 1.0)
    } else {
        1.0
    };
    Some((
        natural_width_world * fit_scale,
        font_height_world * fit_scale,
    ))
}

fn rectangles_share_claim_edge(a: Rect, b: Rect) -> bool {
    let overlap_x = (a.right.min(b.right) - a.left.max(b.left)).max(0.0);
    let overlap_y = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0.0);
    let horizontal_gap = (b.left - a.right).max(a.left - b.right).max(0.0);
    let vertical_gap = (b.top - a.bottom).max(a.top - b.bottom).max(0.0);

    (overlap_x > 0.0 && vertical_gap <= CLAIM_CLUSTER_GAP_WORLD)
        || (overlap_y > 0.0 && horizontal_gap <= CLAIM_CLUSTER_GAP_WORLD)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sequoia_shared::{GuildRef, Region, Resources, Territory};

    use super::{
        CLAIM_LABEL_FONT_MAX_WORLD, ClaimCluster, build_claim_clusters,
        select_claim_label_candidates,
    };
    use crate::territory::{ClientTerritory, ClientTerritoryMap};
    use crate::viewport::Viewport;

    fn viewport_screen_bounds() -> super::Rect {
        super::Rect {
            left: -10_000.0,
            top: -10_000.0,
            right: 10_000.0,
            bottom: 10_000.0,
        }
    }

    fn visible_screen_bounds() -> super::Rect {
        super::Rect {
            left: 0.0,
            top: 0.0,
            right: 800.0,
            bottom: 600.0,
        }
    }

    fn make_map(entries: &[(&str, &str, &str, [i32; 4])]) -> ClientTerritoryMap {
        let mut map = ClientTerritoryMap::new();
        for (territory_name, guild_name, guild_prefix, [left, top, right, bottom]) in entries {
            let territory = Territory {
                guild: GuildRef {
                    uuid: format!("guild-{guild_name}"),
                    name: (*guild_name).to_string(),
                    prefix: (*guild_prefix).to_string(),
                    color: None,
                },
                acquired: Utc::now(),
                location: Region {
                    start: [*left, *top],
                    end: [*right, *bottom],
                },
                resources: Resources::default(),
                connections: Vec::new(),
                runtime: None,
            };
            map.insert(
                (*territory_name).to_string(),
                ClientTerritory::from_territory(territory_name, territory),
            );
        }
        map
    }

    fn cluster(
        guild_name: &str,
        guild_prefix: &str,
        territory_count: usize,
        bounds: [f32; 4],
    ) -> ClaimCluster {
        ClaimCluster {
            guild_name: guild_name.to_string(),
            guild_prefix: guild_prefix.to_string(),
            guild_color: (120, 90, 200),
            territory_count,
            bounds_world: super::Rect {
                left: bounds[0],
                top: bounds[1],
                right: bounds[2],
                bottom: bounds[3],
            },
            territories: vec![super::Rect {
                left: bounds[0],
                top: bounds[1],
                right: bounds[2],
                bottom: bounds[3],
            }],
            headquarters: None,
            centroid_world: [(bounds[0] + bounds[2]) * 0.5, (bounds[1] + bounds[3]) * 0.5],
        }
    }

    fn measure_units(text: &str) -> f32 {
        text.chars().count() as f32 * 10.0
    }

    #[test]
    fn build_claim_clusters_merges_side_adjacent_territories() {
        let map = make_map(&[
            ("A", "Nia", "NIA", [0, 0, 10, 10]),
            ("B", "Nia", "NIA", [10, 0, 20, 10]),
        ]);

        let clusters = build_claim_clusters(&map);

        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].territory_count, 2);
        assert_eq!(clusters[0].bounds_world.left, 0.0);
        assert_eq!(clusters[0].bounds_world.right, 20.0);
        assert_eq!(clusters[0].bounds_world.top, 0.0);
        assert_eq!(clusters[0].bounds_world.bottom, 10.0);
    }

    #[test]
    fn build_claim_clusters_keeps_disconnected_regions_separate() {
        let map = make_map(&[
            ("A", "Nia", "NIA", [0, 0, 10, 10]),
            ("B", "Nia", "NIA", [260, 0, 270, 10]),
        ]);

        let clusters = build_claim_clusters(&map);

        assert_eq!(clusters.len(), 2);
        assert!(clusters.iter().all(|cluster| cluster.territory_count == 1));
    }

    #[test]
    fn build_claim_clusters_merges_regions_with_small_visual_gap() {
        let map = make_map(&[
            ("A", "Nia", "NIA", [0, 0, 100, 100]),
            ("B", "Nia", "NIA", [108, 0, 208, 100]),
        ]);

        let clusters = build_claim_clusters(&map);

        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].territory_count, 2);
    }

    #[test]
    fn one_gap_joins_the_claim_but_two_split_it_even_at_close_range() {
        let mut map = make_map(&[
            ("A", "Aqua", "AQA", [0, 0, 100, 100]),
            ("B", "Aqua", "AQA", [200, 0, 300, 100]),
            ("C", "Aqua", "AQA", [300, 0, 400, 100]),
            ("D", "Aqua", "AQA", [400, 0, 500, 100]),
            ("Pass", "Fire", "F", [100, 0, 200, 100]),
            ("Road", "Fire", "F", [100, 100, 200, 200]),
        ]);
        map.get_mut("Pass").unwrap().territory.connections =
            vec!["A".into(), "B".into(), "Road".into()];
        map.get_mut("C").unwrap().territory.connections = vec!["B".into(), "D".into()];
        let joined = build_claim_clusters(&map);
        assert_eq!(joined[0].territory_count, 4);
        assert_eq!(joined[0].centroid_world, [275.0, 50.0]);
        map.get_mut("Pass").unwrap().territory.connections.remove(0);
        map.get_mut("A").unwrap().territory.connections = vec!["Road".into()];
        let split = build_claim_clusters(&map);
        assert_eq!((split[0].territory_count, split[1].territory_count), (1, 3));
    }

    #[test]
    fn label_center_stays_on_owned_land_and_off_the_crown() {
        let mut group = cluster("Black Fangs", "BFS", 8, [0., 0., 400., 600.]);
        let hq = super::Rect {
            left: 100.,
            right: 300.,
            top: 200.,
            bottom: 370.,
        };
        let owned = super::Rect {
            left: 100.,
            right: 250.,
            top: 420.,
            bottom: 550.,
        };
        group.territories = vec![hq, owned];
        let vp = Viewport {
            offset_x: 0.,
            offset_y: 0.,
            scale: 0.25,
        };
        let labels = select_claim_label_candidates(
            &[group],
            &vp,
            viewport_screen_bounds(),
            &[hq],
            10.,
            measure_units,
        );
        assert!(!labels[0].text_bounds_world.intersects(hq));
        assert!(labels[0].center_world[1] >= owned.top);
    }

    #[test]
    fn build_claim_clusters_does_not_merge_corner_touching_territories() {
        let map = make_map(&[
            ("A", "Nia", "NIA", [0, 0, 10, 10]),
            ("B", "Nia", "NIA", [10, 10, 20, 20]),
        ]);

        let clusters = build_claim_clusters(&map);

        assert_eq!(clusters.len(), 2);
    }

    #[test]
    fn claim_labels_require_large_enough_clusters() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![cluster(
            "Aurora Dominion",
            "AUR",
            3,
            [0.0, 0.0, 1400.0, 500.0],
        )];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert!(labels.is_empty());
    }

    #[test]
    fn claim_labels_use_prefix_below_full_name_zoom_threshold() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.13,
        };
        let clusters = vec![cluster("Aurora", "AUR", 12, [0.0, 0.0, 1400.0, 500.0])];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "AUR");
        assert!(labels[0].font_height_world <= CLAIM_LABEL_FONT_MAX_WORLD);
    }

    #[test]
    fn claim_labels_use_full_name_when_it_fits_at_closer_zoom() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![cluster("Aurora", "AUR", 12, [0.0, 0.0, 1400.0, 500.0])];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "Aurora");
    }

    #[test]
    fn claim_labels_fall_back_to_prefix_when_full_name_is_too_wide() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![cluster(
            "The Long Dominion Collective",
            "TLDC",
            12,
            [0.0, 0.0, 1400.0, 500.0],
        )];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "TLDC");
    }

    #[test]
    fn disconnected_claims_each_get_a_label_when_zoomed_out() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![
            cluster(
                "Paladins United",
                "PUN",
                4,
                [-800.0, -4200.0, -200.0, -3600.0],
            ),
            cluster(
                "Paladins United",
                "PUN",
                5,
                [200.0, -3600.0, 1200.0, -2400.0],
            ),
        ];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 2);
        assert!(labels.iter().all(|l| l.text == "PUN"));
        assert_eq!(labels[0].territory_count, 5);
        assert_eq!(labels[1].territory_count, 4);
    }

    #[test]
    fn claim_labels_show_compact_fallback_for_small_visible_enclave() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![cluster("Aequitas", "Aeq", 1, [0.0, 0.0, 173.0, 153.0])];

        let crown = super::Rect::from_center_size([86., 45.], 70., 70.);
        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[crown],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert!(labels[0].text_bounds_world.top > crown.bottom);
        assert_eq!(labels[0].text, "Aeq");
        assert_eq!(labels[0].territory_count, 1);
    }

    #[test]
    fn claim_labels_emit_only_one_compact_fallback_per_guild() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.24,
        };
        let clusters = vec![
            cluster("Paladins United", "PUN", 1, [0.0, 0.0, 173.0, 153.0]),
            cluster("Paladins United", "PUN", 1, [260.0, 40.0, 433.0, 193.0]),
        ];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "PUN");
        assert_eq!(labels[0].territory_count, 1);
    }

    #[test]
    fn larger_claim_keeps_label_when_candidates_overlap() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.14,
        };
        let clusters = vec![
            cluster("Magnus", "MAGNUS", 12, [0.0, 0.0, 1400.0, 500.0]),
            cluster("Citadel", "CITADEL", 10, [500.0, 0.0, 1900.0, 500.0]),
        ];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            viewport_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "Magnus");
        assert_eq!(labels[0].territory_count, 12);
    }

    #[test]
    fn offscreen_claim_does_not_hide_visible_claim() {
        let vp = Viewport {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 0.16,
        };
        let clusters = vec![
            cluster(
                "Paladins United",
                "PUN",
                4,
                [-6000.0, 200.0, -5000.0, 1000.0],
            ),
            cluster("Paladins United", "PUN", 5, [1000.0, 200.0, 2000.0, 1000.0]),
        ];

        let labels = select_claim_label_candidates(
            &clusters,
            &vp,
            visible_screen_bounds(),
            &[],
            10.0,
            measure_units,
        );

        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].text, "PUN");
        assert_eq!(labels[0].territory_count, 5);
        assert!(
            labels[0]
                .text_bounds_screen
                .intersects(visible_screen_bounds())
        );
    }
}
