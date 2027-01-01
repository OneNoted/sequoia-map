use std::collections::{HashSet, VecDeque};

use tiny_skia::{LineCap, PathBuilder, Pixmap, Rect, Stroke, Transform};

use super::super::MapImageError;
use super::super::assets::Assets;
use super::super::glyphs::draw_text;
use super::super::paint::{draw_crown, fill_rect, solid_paint};
use super::super::palette::{self, color};
use super::ground::{Area, Ground, NIGHT};
use super::overview::{free, name, outline, style};
use super::regions::{Mask, Paints, regions};
use super::{View, World, tint};

pub(super) const WIDTH: u32 = 1024;
pub(super) const HEIGHT: u32 = 600;

const FOCUS: (f32, f32) = (704.0, 214.0);
const REACH: (f32, f32) = (300.0, 196.0);
const OPEN: (f32, f32) = (400.0, 390.0);
const HOPS: u32 = 3;
const LINE: usize = 13;
const CROWN: u32 = 32;
const LOST: [u8; 3] = [226, 92, 92];

fn view(world: &World, focus: usize) -> View {
    let land = &world.lands[focus];
    let middle = |low: i32, high: i32| (low + high + 1) as f32 / 2.0;
    let (x, z) = (
        middle(land.bounds[0], land.bounds[2]),
        middle(land.bounds[1], land.bounds[3]),
    );
    let (mut wide, mut high) = (150.0_f32, 100.0_f32);
    for &link in &land.links {
        let [left, top, right, bottom] = world.lands[link].bounds;
        wide = wide.max((x - left as f32).max(right as f32 - x));
        high = high.max((z - top as f32).max(bottom as f32 - z));
    }
    let scale = (REACH.0 / wide).min(REACH.1 / high).clamp(0.45, 1.5);
    View {
        left: x,
        top: z,
        scale,
        x: FOCUS.0,
        y: FOCUS.1,
    }
}

pub(super) fn externals(world: &World, focus: usize) -> HashSet<usize> {
    let owner = world.lands[focus].owner;
    let mut seen = HashSet::from([focus]);
    let mut next = VecDeque::from([(focus, 0)]);
    while let Some((at, hops)) = next.pop_front() {
        if hops == HOPS {
            continue;
        }
        for &link in &world.lands[at].links {
            if seen.insert(link) {
                next.push_back((link, hops + 1));
            }
        }
    }
    seen.remove(&focus);
    seen.retain(|&at| owner.is_some() && world.lands[at].owner == owner);
    seen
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
    let land = &world.lands[focus];
    Mask::new(world, WIDTH, HEIGHT, |_| view).paint(&mut canvas, world, |house| {
        if land.owner == Some(house) {
            Paints {
                fill: 0.3,
                edge: 0.9,
                border: 2,
            }
        } else {
            Paints {
                fill: 0.16,
                edge: 0.5,
                border: 2,
            }
        }
    });
    let near = externals(world, focus);
    for (at, other) in world.lands.iter().enumerate() {
        if let Some(rect) = view.rect(other) {
            if near.contains(&at) {
                fill_rect(&mut canvas, rect, tint([255, 255, 255], 0.13));
            }
            outline(&mut canvas, rect, tint(NIGHT, 0.55), 1.0);
        }
    }
    links(&mut canvas, world, focus, view);

    let mut taken = Vec::new();
    if let Some(rect) = view.rect(land) {
        outline(&mut canvas, rect, palette::GOLD, 4.0);
    }
    if land.headquarters {
        let half = CROWN as f32 / 2.0;
        let at = (FOCUS.0 - half, FOCUS.1 - half);
        draw_crown(&mut canvas, &assets.crown, at, CROWN);
        taken.extend(Rect::from_xywh(at.0, at.1, CROWN as f32, CROWN as f32));
    }
    for &link in &land.links {
        title(&mut canvas, world, link, view, assets, &mut taken);
    }
    if let Some(open) = Rect::from_ltrb(OPEN.0, 0.0, WIDTH as f32, OPEN.1) {
        for region in regions(world)
            .into_iter()
            .filter(|region| Some(region.owner) != land.owner)
        {
            name(
                &mut canvas,
                world,
                assets,
                &region,
                &mut taken,
                |_| view,
                (open, 4),
            );
        }
    }
    Ok(canvas)
}

fn links(canvas: &mut Pixmap, world: &World, focus: usize, view: View) {
    let owner = world.lands[focus].owner;
    let line = |canvas: &mut Pixmap, ends: &[(usize, usize)], ink, width| {
        let mut path = PathBuilder::new();
        for &(from, to) in ends {
            let (x1, y1) = view.centre(&world.lands[from]);
            let (x2, y2) = view.centre(&world.lands[to]);
            path.move_to(x1, y1);
            path.line_to(x2, y2);
        }
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        if let Some(path) = path.finish() {
            canvas.stroke_path(
                &path,
                &solid_paint(ink),
                &stroke,
                Transform::identity(),
                None,
            );
        }
    };
    let mut plain = Vec::new();
    for (at, land) in world.lands.iter().enumerate() {
        plain.extend(land.links.iter().filter(|&&to| to > at).map(|&to| (at, to)));
    }
    line(canvas, &plain, tint([255, 255, 255], 0.14), 1.5);
    let (held, lost): (Vec<_>, Vec<_>) = world.lands[focus]
        .links
        .iter()
        .map(|&to| (focus, to))
        .partition(|(_, to)| owner.is_some() && world.lands[*to].owner == owner);
    for (ends, ink) in [(held, palette::GOLD), (lost, tint(LOST, 1.0))] {
        line(canvas, &ends, tint(NIGHT, 0.8), 7.0);
        line(canvas, &ends, ink, 3.0);
    }
}

fn title(
    canvas: &mut Pixmap,
    world: &World,
    at: usize,
    view: View,
    assets: &Assets,
    taken: &mut Vec<Rect>,
) {
    let land = &world.lands[at];
    let style = style(2, color(palette::TEXT));
    let mut lines: Vec<String> = Vec::new();
    for word in land.name.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.len() + word.len() < LINE => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    let wide = lines
        .iter()
        .map(|line| assets.regular.width(line, 2))
        .fold(0.0, f32::max);
    let high = lines.len() as f32 * 20.0;
    let (x, y) = view.centre(land);
    for shift in [0.0, 18.0, -18.0, 36.0, -36.0] {
        let top = y - high / 2.0 + shift;
        let Some(rect) = Rect::from_xywh(x - wide / 2.0 - 2.0, top - 2.0, wide + 4.0, high) else {
            continue;
        };
        if !free(taken, rect) {
            continue;
        }
        for (row, line) in lines.iter().enumerate() {
            let left = x - assets.regular.width(line, 2) / 2.0;
            draw_text(
                canvas,
                &assets.regular,
                line,
                (left, top + row as f32 * 20.0),
                style,
            );
        }
        taken.push(rect);
        return;
    }
}
