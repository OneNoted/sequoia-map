#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use std::sync::{Arc, Mutex};

use futures::stream::{FuturesUnordered, StreamExt};
use js_sys::Reflect;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, Response};

use sequoia_map_engine::viewport::Viewport;
use sequoia_shared::{MAP_TILES, MapTile};

use crate::assets::versioned_app_asset_url;

const STARTUP_CONCURRENCY: usize = 6;
const HQ_UPGRADE_CONCURRENCY: usize = 2;
const NEAR_PREFETCH_PADDING_WORLD: f64 = 1024.0;

type WorldBounds = (f64, f64, f64, f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TileQuality {
    Low,
    High,
}

#[derive(Debug, Clone)]
pub struct TileFetchContext {
    viewport: Viewport,
    canvas_width: f64,
    canvas_height: f64,
}

impl TileFetchContext {
    pub fn new(viewport: Viewport, canvas_width: f64, canvas_height: f64) -> Self {
        Self {
            viewport,
            canvas_width: canvas_width.max(1.0),
            canvas_height: canvas_height.max(1.0),
        }
    }

    fn viewport_bounds(&self) -> WorldBounds {
        let (wx1, wz1) = self.viewport.screen_to_world(0.0, 0.0);
        let (wx2, wz2) = self
            .viewport
            .screen_to_world(self.canvas_width, self.canvas_height);
        (wx1.min(wx2), wz1.min(wz2), wx1.max(wx2), wz1.max(wz2))
    }
}

/// A downloaded map tile with its world coordinate bounds.
#[derive(Clone)]
pub struct LoadedTile {
    pub id: usize,
    pub quality: TileQuality,
    /// Where the image is, to download again when a renderer needs it a second time: tiles
    /// are cached for a year under a versioned URL, so that comes from the browser's cache.
    pub src: Arc<str>,
    /// The encoded image as downloaded, until the first renderer takes it to decode. The
    /// renderer drops the decoded pixels once they are uploaded, so after that neither copy
    /// stays in memory.
    pub image: Arc<Mutex<Option<Blob>>>,
    pub x1: i32,
    pub z1: i32,
    pub x2: i32,
    pub z2: i32,
}

/// World area covered by the loaded tiles: (min x, min z, max x, max z).
pub(crate) fn tile_world_bounds(tiles: &[LoadedTile]) -> Option<(f64, f64, f64, f64)> {
    tiles.iter().fold(None, |bounds, tile| {
        let x1 = f64::from(tile.x1.min(tile.x2));
        let z1 = f64::from(tile.z1.min(tile.z2));
        // Tile bounds are inclusive.
        let x2 = f64::from(tile.x1.max(tile.x2)) + 1.0;
        let z2 = f64::from(tile.z1.max(tile.z2)) + 1.0;
        Some(match bounds {
            None => (x1, z1, x2, z2),
            Some((min_x, min_z, max_x, max_z)) => {
                (min_x.min(x1), min_z.min(z1), max_x.max(x2), max_z.max(z2))
            }
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupTileMode {
    LowOnly,
    HighOnly,
    ProgressiveLowToHigh,
}

fn select_startup_tile_mode(
    save_data: bool,
    effective_type: Option<&str>,
    downlink_mbps: f64,
) -> StartupTileMode {
    if save_data {
        StartupTileMode::LowOnly
    } else if effective_type == Some("4g") && downlink_mbps >= 8.0 {
        StartupTileMode::HighOnly
    } else {
        StartupTileMode::ProgressiveLowToHigh
    }
}

pub fn fetch_tiles(tiles: RwSignal<Vec<LoadedTile>>, context: TileFetchContext) {
    tiles.set(Vec::new());
    let passes: &[(TileQuality, usize)] = match detect_startup_tile_mode() {
        StartupTileMode::LowOnly => &[(TileQuality::Low, STARTUP_CONCURRENCY)],
        StartupTileMode::HighOnly => &[(TileQuality::High, STARTUP_CONCURRENCY)],
        StartupTileMode::ProgressiveLowToHigh => &[
            (TileQuality::Low, STARTUP_CONCURRENCY),
            (TileQuality::High, HQ_UPGRADE_CONCURRENCY),
        ],
    };
    let order = tile_order(&context);
    wasm_bindgen_futures::spawn_local(async move {
        let mut active = FuturesUnordered::new();
        for &(quality, limit) in passes {
            let mut in_pass = 0;
            for &id in &order {
                while active.len() >= STARTUP_CONCURRENCY || in_pass >= limit {
                    if active.next().await == Some(quality) {
                        in_pass -= 1;
                    }
                }
                if tiles.is_disposed() {
                    return;
                }
                active.push(async move {
                    load_tile(tiles, id, quality).await;
                    quality
                });
                in_pass += 1;
            }
        }
        while active.next().await.is_some() {}
    });
}

fn detect_startup_tile_mode() -> StartupTileMode {
    let Some(window) = web_sys::window() else {
        return StartupTileMode::ProgressiveLowToHigh;
    };

    let Ok(navigator) = Reflect::get(window.as_ref(), &JsValue::from_str("navigator")) else {
        return StartupTileMode::ProgressiveLowToHigh;
    };
    let Ok(connection) = Reflect::get(&navigator, &JsValue::from_str("connection")) else {
        return StartupTileMode::ProgressiveLowToHigh;
    };

    let save_data = Reflect::get(&connection, &JsValue::from_str("saveData"))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    let effective_type = Reflect::get(&connection, &JsValue::from_str("effectiveType"))
        .ok()
        .and_then(|value| value.as_string())
        .map(|value| value.to_ascii_lowercase());

    let downlink_mbps = Reflect::get(&connection, &JsValue::from_str("downlink"))
        .ok()
        .and_then(|value| value.as_f64())
        .unwrap_or(0.0);

    select_startup_tile_mode(save_data, effective_type.as_deref(), downlink_mbps)
}

fn tile_order(context: &TileFetchContext) -> Vec<usize> {
    let view = context.viewport_bounds();
    let near = expand_bounds(view, NEAR_PREFETCH_PADDING_WORLD);
    let center = bounds_center(view);
    let priority = |id: usize| {
        let tile = &MAP_TILES[id];
        let point = bounds_center(job_bounds(tile));
        let distance = distance_sq_to_point(point, center);
        if intersects_bounds(tile, view) {
            (0, 0.0, distance)
        } else {
            let group = if intersects_bounds(tile, near) { 1 } else { 2 };
            (group, distance_sq_to_bounds(point, view), distance)
        }
    };
    let mut ids: Vec<_> = (0..MAP_TILES.len()).collect();
    ids.sort_by(|&a, &b| {
        let (group, edge, center) = priority(a);
        let other = priority(b);
        group
            .cmp(&other.0)
            .then_with(|| edge.total_cmp(&other.1))
            .then_with(|| center.total_cmp(&other.2))
    });
    ids
}

fn intersects_bounds(job: &MapTile, bounds: WorldBounds) -> bool {
    let (x1, z1, x2, z2) = job_bounds(job);
    x1 < bounds.2 && x2 > bounds.0 && z1 < bounds.3 && z2 > bounds.1
}

fn bounds_center(bounds: WorldBounds) -> (f64, f64) {
    ((bounds.0 + bounds.2) * 0.5, (bounds.1 + bounds.3) * 0.5)
}

fn expand_bounds(bounds: WorldBounds, padding: f64) -> WorldBounds {
    (
        bounds.0 - padding,
        bounds.1 - padding,
        bounds.2 + padding,
        bounds.3 + padding,
    )
}

fn job_bounds(job: &MapTile) -> WorldBounds {
    let x1 = job.x1.min(job.x2) as f64;
    let z1 = job.z1.min(job.z2) as f64;
    let x2 = job.x1.max(job.x2) as f64 + 1.0;
    let z2 = job.z1.max(job.z2) as f64 + 1.0;
    (x1, z1, x2, z2)
}

fn distance_sq_to_point(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dz = a.1 - b.1;
    dx * dx + dz * dz
}

fn distance_sq_to_bounds(point: (f64, f64), bounds: WorldBounds) -> f64 {
    let dx = if point.0 < bounds.0 {
        bounds.0 - point.0
    } else if point.0 > bounds.2 {
        point.0 - bounds.2
    } else {
        0.0
    };
    let dz = if point.1 < bounds.1 {
        bounds.1 - point.1
    } else if point.1 > bounds.3 {
        point.1 - bounds.3
    } else {
        0.0
    };
    dx * dx + dz * dz
}

async fn load_tile(tiles: RwSignal<Vec<LoadedTile>>, id: usize, quality: TileQuality) {
    let tile = &MAP_TILES[id];
    let src = tile_src(tile.file, quality);
    let mut image = fetch_blob(&src).await;
    if image.is_none() && quality == TileQuality::High && !tiles.is_disposed() {
        image = fetch_blob(&src).await;
    }
    if let Some(image) = image {
        upsert_tile(
            tiles,
            LoadedTile {
                id,
                quality,
                src: src.into(),
                image: Arc::new(Mutex::new(Some(image))),
                x1: tile.x1,
                z1: tile.z1,
                x2: tile.x2,
                z2: tile.z2,
            },
        );
    }
}

/// Downloads `src` into a blob, which keeps its bytes outside WebAssembly memory.
pub(crate) async fn fetch_blob(src: &str) -> Option<Blob> {
    let response = JsFuture::from(web_sys::window()?.fetch_with_str(src))
        .await
        .ok()?
        .dyn_into::<Response>()
        .ok()?;
    if !response.ok() {
        return None;
    }
    JsFuture::from(response.blob().ok()?)
        .await
        .ok()?
        .dyn_into::<Blob>()
        .ok()
}

fn tile_src(filename: &str, quality: TileQuality) -> String {
    match quality {
        TileQuality::Low => versioned_app_asset_url(&format!("tiles/lq/{filename}")),
        TileQuality::High => versioned_app_asset_url(&format!("tiles/{filename}")),
    }
}

fn upsert_tile(tiles_signal: RwSignal<Vec<LoadedTile>>, incoming: LoadedTile) {
    // The map may have unmounted while the tile downloaded.
    tiles_signal.try_update(|loaded| {
        if let Some(existing) = loaded.iter_mut().find(|tile| tile.id == incoming.id) {
            if incoming.quality >= existing.quality {
                *existing = incoming;
            }
            return;
        }

        loaded.push(incoming);
        loaded.sort_by_key(|tile| tile.id);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        MAP_TILES, StartupTileMode, TileFetchContext, Viewport, select_startup_tile_mode,
        tile_order,
    };

    #[test]
    fn both_passes_start_in_view_and_cover_every_tile_once() {
        let view = Viewport {
            scale: 2.0,
            offset_x: 2676.0,
            offset_y: 3312.0,
        };
        let mut order = tile_order(&TileFetchContext::new(view, 370.0, 345.0));
        assert_eq!(MAP_TILES[order[0]].file, "main-5-1.webp");
        order.sort_unstable();
        assert_eq!(order, (0..MAP_TILES.len()).collect::<Vec<_>>());
    }

    #[test]
    fn startup_mode_honors_data_saver() {
        assert_eq!(
            select_startup_tile_mode(true, Some("4g"), 100.0),
            StartupTileMode::LowOnly
        );
    }

    #[test]
    fn a_slow_connection_still_upgrades_to_full_detail() {
        for network in ["slow-2g", "2g", "3g", "4g"] {
            assert_eq!(
                select_startup_tile_mode(false, Some(network), 0.5),
                StartupTileMode::ProgressiveLowToHigh
            );
        }
    }

    #[test]
    fn startup_mode_uses_high_only_on_fast_4g() {
        assert_eq!(
            select_startup_tile_mode(false, Some("4g"), 9.0),
            StartupTileMode::HighOnly
        );
    }

    #[test]
    fn startup_mode_uses_progressive_when_network_info_is_unknown() {
        assert_eq!(
            select_startup_tile_mode(false, None, 0.0),
            StartupTileMode::ProgressiveLowToHigh
        );
        assert_eq!(
            select_startup_tile_mode(false, Some("wifi"), 100.0),
            StartupTileMode::ProgressiveLowToHigh
        );
    }
}
