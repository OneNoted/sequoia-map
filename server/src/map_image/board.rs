mod closeup;
mod ground;
mod overview;
mod regions;

use std::collections::{BTreeMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use sequoia_shared::{Territory, TerritoryMap, guild_color};
use tiny_skia::{ColorU8, Pixmap, Rect};
use tokio::sync::Semaphore;

use super::MapImageError;
use super::assets::Assets;
use ground::Ground;

const JPEG_QUALITY: u8 = 88;
const KEPT: usize = 24;
const WAITING: usize = 24;
const DRAWING: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Land {
    name: String,
    bounds: [i32; 4],
    owner: Option<usize>,
    acquired: DateTime<Utc>,
    headquarters: bool,
    links: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct House {
    uuid: String,
    prefix: String,
    name: String,
    color: [u8; 3],
    lands: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct World {
    as_of: DateTime<Utc>,
    lands: Vec<Land>,
    houses: Vec<House>,
}

impl World {
    pub fn new(territories: &TerritoryMap, now: DateTime<Utc>) -> Self {
        let mut named: Vec<(&String, &Territory)> = territories.iter().collect();
        named.sort_unstable_by_key(|(name, _)| *name);
        let index: BTreeMap<&str, usize> = named
            .iter()
            .enumerate()
            .map(|(at, (name, _))| (name.as_str(), at))
            .collect();
        let houses = houses(&named);
        let lands = named
            .iter()
            .map(|(name, land)| {
                let place = &land.location;
                Land {
                    name: (*name).clone(),
                    bounds: [place.left(), place.top(), place.right(), place.bottom()],
                    owner: houses.iter().position(|house| {
                        !land.guild.is_unclaimed() && house.uuid == land.guild.uuid
                    }),
                    acquired: land.acquired,
                    headquarters: land
                        .runtime
                        .as_ref()
                        .and_then(|runtime| runtime.headquarters)
                        .unwrap_or(false),
                    links: land
                        .connections
                        .iter()
                        .filter_map(|link| index.get(link.as_str()).copied())
                        .collect(),
                }
            })
            .collect();
        Self {
            as_of: now.duration_trunc(TimeDelta::minutes(1)).unwrap_or(now),
            lands,
            houses,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lands.is_empty()
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        self.lands
            .iter()
            .position(|land| land.name.eq_ignore_ascii_case(name.trim()))
    }

    fn house(&self, land: &Land) -> Option<&House> {
        land.owner.and_then(|owner| self.houses.get(owner))
    }

    fn held(&self, land: &Land) -> String {
        super::scene::held_label((self.as_of - land.acquired).num_seconds())
    }
}

fn houses(named: &[(&String, &Territory)]) -> Vec<House> {
    let mut found: BTreeMap<&str, House> = BTreeMap::new();
    for (_, land) in named {
        let guild = &land.guild;
        if guild.is_unclaimed() {
            continue;
        }
        found
            .entry(guild.uuid.as_str())
            .or_insert_with(|| {
                let (r, g, b) = guild.color.unwrap_or_else(|| guild_color(&guild.name));
                House {
                    uuid: guild.uuid.clone(),
                    prefix: guild.prefix.trim().to_string(),
                    name: guild.name.trim().to_string(),
                    color: readable([r, g, b]),
                    lands: 0,
                }
            })
            .lands += 1;
    }
    let mut houses: Vec<House> = found.into_values().collect();
    houses.sort_by(|a, b| b.lands.cmp(&a.lands).then_with(|| a.name.cmp(&b.name)));
    houses
}

fn readable([r, g, b]: [u8; 3]) -> [u8; 3] {
    let light = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    let (hue, saturation, lightness) = sequoia_shared::colors::rgb_to_hsl(r, g, b);
    if light >= 110.0 {
        return [r, g, b];
    }
    let mut lifted = (r, g, b);
    for step in 1..=20 {
        let lightness = lightness + (0.9 - lightness) * f64::from(step) / 20.0;
        lifted = sequoia_shared::colors::hsl_to_rgb(hue, saturation.max(0.35), lightness);
        let light = 0.2126 * f32::from(lifted.0)
            + 0.7152 * f32::from(lifted.1)
            + 0.0722 * f32::from(lifted.2);
        if light >= 110.0 {
            break;
        }
    }
    lifted.into()
}

fn tint([r, g, b]: [u8; 3], opacity: f32) -> ColorU8 {
    ColorU8::from_rgba(r, g, b, (opacity * 255.0).round() as u8)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct View {
    left: f32,
    top: f32,
    scale: f32,
    x: f32,
    y: f32,
}

impl View {
    fn point(self, x: f32, z: f32) -> (f32, f32) {
        (
            (x - self.left) * self.scale + self.x,
            (z - self.top) * self.scale + self.y,
        )
    }

    fn centre(self, land: &Land) -> (f32, f32) {
        let [left, top, right, bottom] = land.bounds;
        self.point(
            (left + right + 1) as f32 / 2.0,
            (top + bottom + 1) as f32 / 2.0,
        )
    }

    fn rect(self, land: &Land) -> Option<Rect> {
        let [left, top, right, bottom] = land.bounds;
        let (x1, y1) = self.point(left as f32, top as f32);
        let (x2, y2) = self.point((right + 1) as f32, (bottom + 1) as f32);
        Rect::from_ltrb(x1.round(), y1.round(), x2.round(), y2.round())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Subject {
    Everything,
    Around(usize),
}

type Key = (Subject, u64);

#[derive(Clone)]
pub struct Boards {
    shared: Arc<Shared>,
}

struct Shared {
    root: PathBuf,
    assets: Mutex<Option<Arc<Assets>>>,
    ground: Ground,
    kept: Mutex<VecDeque<(Key, Bytes)>>,
    drawing: Arc<Semaphore>,
    waiting: Semaphore,
}

impl Boards {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            shared: Arc::new(Shared {
                ground: Ground::new(root.join("tiles")),
                root,
                assets: Mutex::new(None),
                kept: Mutex::new(VecDeque::new()),
                drawing: Arc::new(Semaphore::new(DRAWING)),
                waiting: Semaphore::new(WAITING),
            }),
        }
    }

    pub async fn warm(&self) {
        let shared = Arc::clone(&self.shared);
        let warmed = tokio::task::spawn_blocking(move || {
            shared.assets()?;
            shared.ground.prepare()
        })
        .await;
        match warmed {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "could not prepare the map board"),
            Err(error) => tracing::warn!(%error, "preparing the map board stopped"),
        }
    }

    pub async fn draw(&self, world: World, subject: Subject) -> Result<Bytes, MapImageError> {
        let mut hasher = DefaultHasher::new();
        world.hash(&mut hasher);
        let key = (subject, hasher.finish());
        if let Some(bytes) = self.shared.kept(key) {
            return Ok(bytes);
        }
        let _place = self
            .shared
            .waiting
            .try_acquire()
            .map_err(|_| MapImageError::Busy)?;
        let permit = Arc::clone(&self.shared.drawing)
            .acquire_owned()
            .await
            .map_err(|_| MapImageError::Busy)?;
        if let Some(bytes) = self.shared.kept(key) {
            return Ok(bytes);
        }
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let bytes = shared.print(&world, subject)?;
            shared.keep(key, bytes.clone());
            Ok(bytes)
        })
        .await?
    }
}

impl Shared {
    fn print(&self, world: &World, subject: Subject) -> Result<Bytes, MapImageError> {
        let started = Instant::now();
        let assets = self.assets()?;
        let canvas = match subject {
            Subject::Everything => overview::draw(world, &assets, &self.ground)?,
            Subject::Around(land) => closeup::draw(world, land, &assets, &self.ground)?,
        };
        let drawn = started.elapsed();
        let bytes = jpeg(&canvas)?;
        tracing::info!(
            bytes = bytes.len(),
            draw_ms = drawn.as_millis(),
            encode_ms = (started.elapsed() - drawn).as_millis(),
            "drew map board"
        );
        Ok(bytes)
    }

    fn assets(&self) -> Result<Arc<Assets>, MapImageError> {
        let mut slot = super::lock(&self.assets);
        if let Some(assets) = slot.as_ref() {
            return Ok(Arc::clone(assets));
        }
        let assets = Arc::new(Assets::load(&self.root)?);
        *slot = Some(Arc::clone(&assets));
        Ok(assets)
    }

    fn kept(&self, key: Key) -> Option<Bytes> {
        super::lock(&self.kept)
            .iter()
            .find(|(kept, _)| *kept == key)
            .map(|(_, bytes)| bytes.clone())
    }

    fn keep(&self, key: Key, bytes: Bytes) {
        let mut kept = super::lock(&self.kept);
        kept.retain(|((_, world), _)| *world == key.1);
        kept.push_front((key, bytes));
        kept.truncate(KEPT);
    }
}

fn jpeg(canvas: &Pixmap) -> Result<Bytes, MapImageError> {
    let side = |value: u32| u16::try_from(value).map_err(|_| MapImageError::Canvas);
    let mut out = Vec::with_capacity(canvas.data().len() / 8);
    let mut encoder = Encoder::new(&mut out, JPEG_QUALITY);
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder
        .encode(
            canvas.data(),
            side(canvas.width())?,
            side(canvas.height())?,
            ColorType::Rgba,
        )
        .map_err(|error| MapImageError::Encode(error.to_string()))?;
    Ok(out.into())
}

#[cfg(test)]
mod tests;
