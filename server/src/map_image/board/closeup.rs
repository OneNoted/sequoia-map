use tiny_skia::{FillRule, PathBuilder, Pixmap, Rect, StrokeDash, Transform};

use super::super::MapImageError;
use super::super::assets::Assets;
use super::super::paint::{solid_paint, stroke_inset};
use super::super::palette;
use super::ground::{Area, Ground, NIGHT};
use super::label::{Label, Tag, Words, wrapped};
use super::lands::{Line, apart, leaving, meets, stroke, territory, web};
use super::{Land, View, World, tint};

pub(super) const WIDTH: u32 = 1024;
pub(super) const HEIGHT: u32 = 720;

const FOCUS: (f32, f32) = (696.0, 224.0);
const REACH: (f32, f32) = (190.0, 150.0);
const CLOSEST: f32 = 1.6;
const OPEN: [f32; 4] = [372.0, 6.0, 1018.0, 446.0];
const TITLE: [f32; 4] = [42.0, 30.0, 560.0, 74.0];
const CROWN: u32 = 32;
const DOT: f32 = 5.0;
const HELD: [u8; 3] = [255, 255, 255];
const LOST: [u8; 3] = [255, 85, 85];

fn view(world: &World, focus: usize) -> View {
    let land = &world.lands[focus];
    let [left, top, right, bottom] = land.bounds.map(|edge| edge as f32);
    let (x, z) = ((left + right + 1.0) / 2.0, (top + bottom + 1.0) / 2.0);
    let scale = land
        .links
        .iter()
        .map(|&link| {
            let [left, top, right, bottom] = world.lands[link].bounds.map(|edge| edge as f32);
            let wide = (left - x).max(x - right).max(1.0);
            let high = (top - z).max(z - bottom).max(1.0);
            (REACH.0 / wide).min(REACH.1 / high)
        })
        .fold(CLOSEST, f32::min)
        .max(0.45);
    View {
        left: x,
        top: z,
        scale,
        x: FOCUS.0,
        y: FOCUS.1,
    }
}

pub(super) fn draw(
    world: &World,
    focus: usize,
    assets: &Assets,
    ground: &Ground,
) -> Result<Pixmap, MapImageError> {
    let view = view(world, focus);
    let area = Area {
        left: (view.left - view.x / view.scale).floor() as i32,
        top: (view.top - view.y / view.scale).floor() as i32,
        width: (WIDTH as f32 / view.scale).ceil() as i32,
        height: (HEIGHT as f32 / view.scale).ceil() as i32,
    };
    let mut canvas = ground.close(area, (WIDTH, HEIGHT))?;
    for other in &world.lands {
        territory(&mut canvas, world, other, view);
    }
    web(&mut canvas, world, |_| view);

    let land = &world.lands[focus];
    let [left, top, right, bottom] = OPEN;
    let (Some(rect), Some(open)) = (view.rect(land), Rect::from_ltrb(left, top, right, bottom))
    else {
        return Ok(canvas);
    };
    stroke_inset(&mut canvas, rect, palette::GOLD, 3.0, 0.0);
    let mut taken: Vec<Rect> = title(assets, land).into_iter().collect();
    taken.extend(tagged(&mut canvas, world, land, rect, assets, |_| true));

    let lines: Vec<Line> = land
        .links
        .iter()
        .map(|&link| {
            let end = inside(view.centre(land), view.centre(&world.lands[link]), open);
            (leaving(rect, end), end)
        })
        .collect();
    let mut named = Vec::new();
    for (at, &link) in land.links.iter().enumerate() {
        let other = &world.lands[link];
        let found = view
            .rect(other)
            .and_then(|room| room.intersect(&open))
            .and_then(|room| {
                let clear = |spot: Rect| taken.iter().all(|other| apart(*other, spot));
                let away = |spot: Rect| {
                    clear(spot)
                        && lines
                            .iter()
                            .enumerate()
                            .all(|(line, ends)| line == at || !meets(spot, *ends))
                };
                neighbour(world, other, assets, room, away)
                    .or_else(|| neighbour(world, other, assets, room, clear))
            });
        let found = found.or_else(|| beside(other, lines[at], assets, open, &taken));
        taken.extend(found.as_ref().map(|(_, spot, _)| *spot));
        named.push(found);
    }
    for ((at, &link), found) in land.links.iter().enumerate().zip(&named) {
        let held = land.owner.is_some() && world.lands[link].owner == land.owner;
        let (line, dotted) = match found {
            Some((_, spot, true)) => {
                let from = leaving(rect, middle(*spot));
                ((from, leaving(*spot, from)), false)
            }
            _ => (lines[at], true),
        };
        connection(&mut canvas, line, held, dotted);
    }
    for (label, spot, _) in named.iter().flatten() {
        label.draw(&mut canvas, assets, *spot);
    }
    for (at, other) in world.lands.iter().enumerate() {
        let link = land.links.iter().position(|&link| link == at);
        let named = link.and_then(|link| named[link].as_ref());
        if at == focus || named.is_some_and(|(_, _, inside)| *inside) {
            continue;
        }
        if let Some(room) = view.rect(other).and_then(|room| room.intersect(&open)) {
            let spot = tagged(&mut canvas, world, other, room, assets, |spot| {
                taken.iter().all(|other| apart(*other, spot))
                    && lines.iter().all(|ends| !meets(spot, *ends))
            });
            taken.extend(spot);
        }
    }
    Ok(canvas)
}

fn title(assets: &Assets, land: &Land) -> Option<Rect> {
    let [left, top, room, high] = TITLE;
    let wide = (3..=7)
        .rev()
        .map(|cell| assets.regular.width(&land.name, cell))
        .find(|wide| *wide <= room)
        .unwrap_or(room);
    Rect::from_xywh(left, top, wide, high)
}

fn tagged(
    canvas: &mut Pixmap,
    world: &World,
    land: &Land,
    room: Rect,
    assets: &Assets,
    free: impl Fn(Rect) -> bool,
) -> Option<Rect> {
    Tag {
        house: world.house(land)?,
        held: world.held(land),
        crown: land.headquarters.then_some(CROWN),
        largest: 3,
        smallest: 2,
    }
    .draw(canvas, assets, room, free)
}

type Named<'a> = (Label<'a>, Rect, bool);

fn neighbour<'a>(
    world: &World,
    land: &Land,
    assets: &'a Assets,
    room: Rect,
    free: impl Fn(Rect) -> bool,
) -> Option<Named<'a>> {
    let names = wrapped(&land.name, &assets.regular, 2, room.width() - 8.0)?;
    for tagged in [true, false] {
        let house = world.house(land).filter(|_| tagged);
        let tag = house.map(|house| Words {
            text: house.prefix.clone(),
            face: &assets.bold,
            cell: 2,
            ink: tint(house.ink, 1.0),
        });
        let lines = names.iter().map(|text| Words {
            text: text.clone(),
            face: &assets.regular,
            cell: 2,
            ink: palette::TEXT,
        });
        let label = Label {
            crown: land.headquarters.then_some(CROWN).filter(|_| tagged),
            lines: lines.chain(tag).collect(),
        };
        if let Some(spot) = label.within(room, &free) {
            return Some((label, spot, true));
        }
    }
    None
}

fn beside<'a>(
    land: &Land,
    (_, (x, y)): Line,
    assets: &'a Assets,
    open: Rect,
    taken: &[Rect],
) -> Option<Named<'a>> {
    let label = Label {
        crown: None,
        lines: wrapped(&land.name, &assets.regular, 2, 150.0)?
            .into_iter()
            .map(|text| Words {
                text,
                face: &assets.regular,
                cell: 2,
                ink: palette::TEXT,
            })
            .collect(),
    };
    let (wide, high) = label.size();
    let away = DOT + 5.0;
    let (west, east) = (x - wide - away, x + away);
    let (near, far) = if x < FOCUS.0 {
        (west, east)
    } else {
        (east, west)
    };
    let (over, under) = (y - away - high, y + away);
    let spots = [
        (near, y - high / 2.0),
        (x - wide / 2.0, if y < FOCUS.1 { over } else { under }),
        (far, y - high / 2.0),
        (x - wide / 2.0, if y < FOCUS.1 { under } else { over }),
    ];
    let spot = spots
        .into_iter()
        .filter_map(|(left, top)| {
            let left = left.clamp(open.left(), open.right() - wide);
            let top = top.clamp(open.top(), open.bottom() - high);
            Rect::from_xywh(left.round(), top.round(), wide, high)
        })
        .find(|spot| taken.iter().all(|other| apart(*other, *spot)))?;
    Some((label, spot, false))
}

fn middle(rect: Rect) -> (f32, f32) {
    (
        (rect.left() + rect.right()) / 2.0,
        (rect.top() + rect.bottom()) / 2.0,
    )
}

fn connection(canvas: &mut Pixmap, (from, to): Line, held: bool, dotted: bool) {
    let ink = tint(if held { HELD } else { LOST }, 1.0);
    let dash = if held {
        None
    } else {
        StrokeDash::new(vec![9.0, 8.0], 0.0)
    };
    stroke(canvas, (from, to), tint(NIGHT, 0.6), 6.0, None);
    stroke(canvas, (from, to), ink, 2.5, dash);
    if !dotted {
        return;
    }
    for (radius, ink) in [(DOT + 1.5, tint(NIGHT, 0.85)), (DOT, ink)] {
        if let Some(dot) = PathBuilder::from_circle(to.0, to.1, radius) {
            canvas.fill_path(
                &dot,
                &solid_paint(ink),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

pub(super) fn inside(from: (f32, f32), to: (f32, f32), open: Rect) -> (f32, f32) {
    let room = |at: f32, step: f32, low: f32, high: f32| {
        let edge = if step < 0.0 { low } else { high };
        if step.abs() < 0.01 {
            1.0
        } else {
            (edge - at) / step
        }
    };
    let pad = DOT + 3.0;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let share = room(from.0, dx, open.left() + pad, open.right() - pad)
        .min(room(from.1, dy, open.top() + pad, open.bottom() - pad))
        .clamp(0.0, 1.0);
    (from.0 + dx * share, from.1 + dy * share)
}
