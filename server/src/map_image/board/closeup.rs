use tiny_skia::{
    ColorU8, LineCap, Paint, PathBuilder, Pixmap, Rect, Stroke, StrokeDash, Transform,
};

use super::super::MapImageError;
use super::super::assets::Assets;
use super::super::glyphs::draw_text;
use super::super::paint::{draw_crown, fill_rect, solid_paint, stroke_inset};
use super::super::palette::{self, color};
use super::ground::{Area, Ground, NIGHT};
use super::overview::{free, name, style};
use super::regions::regions;
use super::{Land, View, World, tint};

pub(super) const WIDTH: u32 = 1024;
pub(super) const HEIGHT: u32 = 600;

const FOCUS: (f32, f32) = (700.0, 176.0);
const REACH: (f32, f32) = (214.0, 106.0);
const OPEN: [f32; 4] = [372.0, 6.0, 1018.0, 334.0];
const LINE: usize = 13;
const ROW: f32 = 20.0;
const CROWN: u32 = 32;
const FILL: f32 = 0.4;
const EDGE: f32 = 0.92;
const EDGE_BLOCKS: f32 = 4.0;
const DOT: f32 = 5.0;
const HELD: [u8; 3] = [255, 255, 255];
const LOST: [u8; 3] = [255, 85, 85];

fn view(world: &World, focus: usize) -> View {
    let land = &world.lands[focus];
    let middle = |low: i32, high: i32| (low + high + 1) as f32 / 2.0;
    let (x, z) = (
        middle(land.bounds[0], land.bounds[2]),
        middle(land.bounds[1], land.bounds[3]),
    );
    let (mut wide, mut high) = (120.0_f32, 90.0_f32);
    for &link in &land.links {
        let [left, top, right, bottom] = world.lands[link].bounds;
        wide = wide.max((middle(left, right) - x).abs());
        high = high.max((middle(top, bottom) - z).abs());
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
    web(&mut canvas, world, view);

    let land = &world.lands[focus];
    let [left, top, right, bottom] = OPEN;
    let (Some(rect), Some(open)) = (view.rect(land), Rect::from_ltrb(left, top, right, bottom))
    else {
        return Ok(canvas);
    };
    let mut lines = Vec::new();
    for &link in &land.links {
        let held = land.owner.is_some() && world.lands[link].owner == land.owner;
        lines.push(link_to(
            &mut canvas,
            rect,
            view.centre(&world.lands[link]),
            held,
        ));
    }
    stroke_inset(&mut canvas, rect, palette::GOLD, 3.0, 0.0);
    let mut taken = vec![rect];
    for (_, (x, y)) in &lines {
        let size = 2.0 * DOT + 4.0;
        taken.extend(Rect::from_xywh(x - size / 2.0, y - size / 2.0, size, size));
    }
    if land.headquarters {
        let half = CROWN as f32 / 2.0;
        draw_crown(
            &mut canvas,
            &assets.crown,
            (FOCUS.0 - half, FOCUS.1 - half),
            CROWN,
        );
    }
    for &link in &land.links {
        title(
            &mut canvas,
            &world.lands[link],
            view,
            assets,
            &lines,
            &mut taken,
            open,
        );
    }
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
    Ok(canvas)
}

fn territory(canvas: &mut Pixmap, world: &World, land: &Land, view: View) {
    let Some(rect) = view.rect(land) else {
        return;
    };
    let edge = (EDGE_BLOCKS * view.scale).max(2.0);
    let Some(house) = world.house(land) else {
        stroke_inset(canvas, rect, palette::UNCLAIMED, edge, 0.0);
        return;
    };
    fill_rect(canvas, rect, tint(house.color, FILL));
    stroke_inset(canvas, rect, tint(house.color, EDGE), edge, 0.0);
}

fn stroke(
    canvas: &mut Pixmap,
    (from, to): ((f32, f32), (f32, f32)),
    ink: ColorU8,
    width: f32,
    dash: Option<StrokeDash>,
) {
    let mut path = PathBuilder::new();
    path.move_to(from.0, from.1);
    path.line_to(to.0, to.1);
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        dash,
        ..Stroke::default()
    };
    if let Some(path) = path.finish() {
        let paint: Paint = solid_paint(ink);
        canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn web(canvas: &mut Pixmap, world: &World, view: View) {
    for (at, land) in world.lands.iter().enumerate() {
        for &to in land.links.iter().filter(|&&to| to > at) {
            let ends = (view.centre(land), view.centre(&world.lands[to]));
            stroke(canvas, ends, tint(HELD, 0.1), 2.4, None);
            stroke(canvas, ends, tint(HELD, 0.1), 1.0, None);
        }
    }
}

type Line = ((f32, f32), (f32, f32));

fn link_to(canvas: &mut Pixmap, rect: Rect, to: (f32, f32), held: bool) -> Line {
    let (x, y) = (
        (rect.left() + rect.right()) / 2.0,
        (rect.top() + rect.bottom()) / 2.0,
    );
    let (dx, dy) = (to.0 - x, to.1 - y);
    let share = (rect.width() / 2.0 / dx.abs().max(0.01))
        .min(rect.height() / 2.0 / dy.abs().max(0.01))
        .min(1.0);
    let line = ((x + dx * share, y + dy * share), to);
    let ink = tint(if held { HELD } else { LOST }, 1.0);
    let dash = if held {
        None
    } else {
        StrokeDash::new(vec![9.0, 8.0], 0.0)
    };
    stroke(canvas, line, tint(NIGHT, 0.6), 6.0, None);
    stroke(canvas, line, ink, 2.5, dash);
    for (radius, ink) in [(DOT + 1.5, tint(NIGHT, 0.85)), (DOT, ink)] {
        if let Some(dot) = PathBuilder::from_circle(to.0, to.1, radius) {
            canvas.fill_path(
                &dot,
                &solid_paint(ink),
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    line
}

fn crosses(rect: Rect, lines: &[Line]) -> bool {
    lines.iter().any(|(from, to)| {
        (0..=48).any(|step| {
            let share = step as f32 / 48.0;
            let (x, y) = (
                from.0 + (to.0 - from.0) * share,
                from.1 + (to.1 - from.1) * share,
            );
            (rect.left() - 3.0..rect.right() + 3.0).contains(&x)
                && (rect.top() - 3.0..rect.bottom() + 3.0).contains(&y)
        })
    })
}

fn wrapped(name: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in name.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.len() + word.len() < LINE => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

fn title(
    canvas: &mut Pixmap,
    land: &Land,
    view: View,
    assets: &Assets,
    links: &[Line],
    taken: &mut Vec<Rect>,
    open: Rect,
) {
    let lines = wrapped(&land.name);
    let width = |line: &String| assets.regular.width(line, 2);
    let wide = lines.iter().map(width).fold(0.0, f32::max) + 4.0;
    let high = lines.len() as f32 * ROW;
    let (x, y) = view.centre(land);
    let away = DOT + 6.0;
    let (over, under) = (y - away - high, y + away);
    let (first, second) = if y < FOCUS.1 {
        (over, under)
    } else {
        (under, over)
    };
    let middle = y - high / 2.0;
    let (west, east) = (x - wide - away, x + away);
    let (near, far) = if x < FOCUS.0 {
        (west, east)
    } else {
        (east, west)
    };
    let spots = [
        (x - wide / 2.0, first),
        (near, middle),
        (x - wide / 2.0, second),
        (far, middle),
        (near, first),
        (near, second),
    ];
    let placed = |(left, top): (f32, f32)| {
        let left = left.clamp(open.left(), open.right() - wide);
        let top = top.clamp(open.top(), open.bottom() - high);
        Rect::from_xywh(left, top, wide, high)
    };
    let room: Vec<Rect> = spots
        .into_iter()
        .filter_map(placed)
        .filter(|rect| free(taken, *rect))
        .collect();
    let Some(rect) = room
        .iter()
        .find(|rect| !crosses(**rect, links))
        .or(room.first())
        .copied()
    else {
        return;
    };
    for (row, line) in lines.iter().enumerate() {
        let left = rect.left() + (rect.width() - width(line)) / 2.0;
        draw_text(
            canvas,
            &assets.regular,
            line,
            (left, rect.top() + 3.0 + row as f32 * ROW),
            style(2, color(palette::TEXT)),
        );
    }
    taken.push(rect);
}
