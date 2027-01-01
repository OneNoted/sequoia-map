use tiny_skia::{Pixmap, PremultipliedColorU8, Rect};

use super::{Land, View, World};

const TOUCHING: i32 = 14;
const TOGETHER: i32 = 44;
const NOBODY: u8 = 0;

pub(super) struct Region {
    pub(super) owner: usize,
    pub(super) lands: Vec<usize>,
}

fn within(a: &Land, b: &Land, gap: i32) -> bool {
    a.bounds[0] - gap <= b.bounds[2]
        && b.bounds[0] - gap <= a.bounds[2]
        && a.bounds[1] - gap <= b.bounds[3]
        && b.bounds[1] - gap <= a.bounds[3]
}

pub(super) fn touching(a: &Land, b: &Land) -> bool {
    within(a, b, TOUCHING)
}

pub(super) fn regions(world: &World) -> Vec<Region> {
    let mut seen = vec![false; world.lands.len()];
    let mut found = Vec::new();
    for first in 0..world.lands.len() {
        let Some(owner) = world.lands[first].owner.filter(|_| !seen[first]) else {
            continue;
        };
        seen[first] = true;
        let mut lands = vec![first];
        let mut next = 0;
        while let Some(&at) = lands.get(next) {
            next += 1;
            for (other, land) in world.lands.iter().enumerate() {
                if !seen[other]
                    && land.owner == Some(owner)
                    && within(&world.lands[at], land, TOGETHER)
                {
                    seen[other] = true;
                    lands.push(other);
                }
            }
        }
        found.push(Region { owner, lands });
    }
    found
}

pub(super) struct Paints {
    pub(super) fill: f32,
    pub(super) edge: f32,
    pub(super) border: usize,
}

pub(super) struct Mask {
    width: i32,
    height: i32,
    owners: Vec<u8>,
}

impl Mask {
    pub(super) fn new(
        world: &World,
        width: u32,
        height: u32,
        view: impl Fn(&Land) -> View,
    ) -> Self {
        let mut mask = Self {
            width: width as i32,
            height: height as i32,
            owners: vec![NOBODY; (width * height) as usize],
        };
        for land in &world.lands {
            let (Some(owner), Some(rect)) = (land.owner, view(land).rect(land)) else {
                continue;
            };
            let close = (TOUCHING as f32 * view(land).scale / 2.0).ceil();
            mask.set(rect, close as i32, owner);
        }
        mask
    }

    fn set(&mut self, rect: Rect, grow: i32, owner: usize) {
        let owner = u8::try_from(owner + 1).unwrap_or(NOBODY);
        let left = (rect.left() as i32 - grow).clamp(0, self.width);
        let right = (rect.right() as i32 + grow).clamp(0, self.width);
        let inner = rect.top() as i32..rect.bottom() as i32;
        for y in (inner.start - grow).max(0)..(inner.end + grow).min(self.height) {
            let row = (y * self.width) as usize;
            for x in left..right {
                let at = row + x as usize;
                let inside =
                    inner.contains(&y) && (rect.left() as i32..rect.right() as i32).contains(&x);
                if inside || self.owners[at] == NOBODY {
                    self.owners[at] = owner;
                }
            }
        }
    }

    pub(super) fn paint(
        &self,
        canvas: &mut Pixmap,
        world: &World,
        paints: impl Fn(usize) -> Paints,
    ) {
        let inks: Vec<([u8; 3], u32, u32, usize)> = world
            .houses
            .iter()
            .enumerate()
            .map(|(at, house)| {
                let Paints { fill, edge, border } = paints(at);
                let weight = |share: f32| (share * 256.0) as u32;
                (house.color, weight(fill), weight(edge), border)
            })
            .collect();
        let (wide, high) = (self.width as usize, self.height as usize);
        let owners = &self.owners;
        for (row, pixels) in canvas.pixels_mut().chunks_exact_mut(wide).enumerate() {
            let start = row * wide;
            for (column, pixel) in pixels.iter_mut().enumerate() {
                let at = start + column;
                let owner = owners[at];
                let Some((color, fill, edge, reach)) = usize::from(owner)
                    .checked_sub(1)
                    .and_then(|house| inks.get(house))
                else {
                    continue;
                };
                let inside = column >= *reach
                    && column + reach < wide
                    && row >= *reach
                    && row + reach < high
                    && owners[at - reach] == owner
                    && owners[at + reach] == owner
                    && owners[at - reach * wide] == owner
                    && owners[at + reach * wide] == owner;
                *pixel = blend(*pixel, *color, if inside { *fill } else { *edge });
            }
        }
    }
}

fn blend(under: PremultipliedColorU8, over: [u8; 3], weight: u32) -> PremultipliedColorU8 {
    let mix = |low: u8, high: u8| {
        ((u32::from(low) * (256 - weight) + u32::from(high) * weight) >> 8) as u8
    };
    PremultipliedColorU8::from_rgba(
        mix(under.red(), over[0]),
        mix(under.green(), over[1]),
        mix(under.blue(), over[2]),
        u8::MAX,
    )
    .unwrap_or(under)
}
