use tiny_skia::{
    Color, ColorU8, GradientStop, IntSize, LinearGradient, Paint, PathBuilder, Pixmap, Point, Rect,
    SpreadMode, Stroke, Transform,
};

use super::super::MapImageError;
use super::super::assets::Assets;
use super::super::glyphs::{Face, TextStyle, draw_text};
use super::super::paint::{draw_crown, fill_rect, solid_paint};
use super::super::palette::{self, color};
use super::ground::{Area, Ground, NIGHT};
use super::regions::{Mask, Paints, Region, regions, touching};
use super::{Land, View, World, tint};

pub(super) const WIDTH: u32 = 2000;
pub(super) const HEIGHT: u32 = 1500;

const MAIN: Area = Area {
    left: -2522,
    top: -5740,
    width: 4214,
    height: 5622,
};
const MAIN_WIDTH: u32 = 1124;
const REALM: Area = Area {
    left: -1120,
    top: -6620,
    width: 520,
    height: 880,
};
const REALM_AT: (i32, i32, u32, u32) = (1812, 1215, 138, 234);

const PANEL_LEFT: f32 = 1190.0;
const PANEL_RIGHT: f32 = 1950.0;
const ROW: f32 = 50.0;
const ROWS: usize = 17;
const CAPTURES: usize = 6;
const CROWN: u32 = 32;

pub(super) fn ground(ground: &Ground) -> Result<Pixmap, MapImageError> {
    let pixels = [NIGHT[0], NIGHT[1], NIGHT[2], u8::MAX].repeat((WIDTH * HEIGHT) as usize);
    let mut canvas = IntSize::from_wh(WIDTH, HEIGHT)
        .and_then(|size| Pixmap::from_vec(pixels, size))
        .ok_or(MapImageError::Canvas)?;
    ground.place(&mut canvas, MAIN, (0, 0, MAIN_WIDTH, HEIGHT))?;
    ground.place(&mut canvas, REALM, REALM_AT)?;
    Ok(canvas)
}

fn view(land: &Land) -> View {
    if land.bounds[3] < MAIN.top {
        let (x, y, width, _) = REALM_AT;
        View {
            left: REALM.left as f32,
            top: REALM.top as f32,
            scale: width as f32 / REALM.width as f32,
            x: x as f32,
            y: y as f32,
        }
    } else {
        View {
            left: MAIN.left as f32,
            top: MAIN.top as f32,
            scale: HEIGHT as f32 / MAIN.height as f32,
            x: 0.0,
            y: 0.0,
        }
    }
}

pub(super) fn draw(
    world: &World,
    assets: &Assets,
    ground: &Ground,
) -> Result<Pixmap, MapImageError> {
    let mut canvas = ground.overview()?;
    Mask::new(world, WIDTH, HEIGHT, view).paint(&mut canvas, world, |_| Paints {
        fill: 0.42,
        edge: 0.95,
        border: 3,
    });
    links(&mut canvas, world);
    for land in &world.lands {
        if let Some(rect) = view(land).rect(land) {
            outline(&mut canvas, rect, tint(NIGHT, 0.3), 1.0);
        }
    }
    let mut taken = Vec::new();
    for land in world.lands.iter().filter(|land| land.headquarters) {
        if let Some(rect) = view(land).rect(land) {
            outline(&mut canvas, rect, palette::GOLD, 3.0);
            let (x, y) = view(land).centre(land);
            let half = CROWN as f32 / 2.0;
            draw_crown(&mut canvas, &assets.crown, (x - half, y - half), CROWN);
            taken.extend(Rect::from_xywh(
                x - half,
                y - half,
                CROWN as f32,
                CROWN as f32,
            ));
        }
    }
    if let Some(whole) = Rect::from_xywh(0.0, 0.0, WIDTH as f32, HEIGHT as f32) {
        for region in regions(world) {
            name(
                &mut canvas,
                world,
                assets,
                &region,
                &mut taken,
                view,
                (whole, 9),
            );
        }
    }
    panel(&mut canvas, world, assets);
    Ok(canvas)
}

fn links(canvas: &mut Pixmap, world: &World) {
    let mut path = PathBuilder::new();
    for (at, land) in world.lands.iter().enumerate() {
        for &other in &land.links {
            let to = &world.lands[other];
            if other <= at || touching(land, to) || view(land) != view(to) {
                continue;
            }
            let (x1, y1) = view(land).centre(land);
            let (x2, y2) = view(to).centre(to);
            path.move_to(x1, y1);
            path.line_to(x2, y2);
        }
    }
    if let Some(path) = path.finish() {
        let stroke = Stroke {
            width: 2.0,
            ..Stroke::default()
        };
        let paint = solid_paint(tint([255, 255, 255], 0.28));
        canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

pub(super) fn style(cell: u32, fill: Color) -> TextStyle {
    TextStyle {
        cell,
        fill,
        halo: color(palette::HALO),
        halo_width: (cell / 2).clamp(2, 4) as f32,
    }
}

pub(super) fn outline(canvas: &mut Pixmap, rect: Rect, ink: ColorU8, width: f32) {
    let mut paint = solid_paint(ink);
    paint.anti_alias = false;
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    for side in [
        Rect::from_ltrb(left, top, right, top + width),
        Rect::from_ltrb(left, bottom - width, right, bottom),
        Rect::from_ltrb(left, top + width, left + width, bottom - width),
        Rect::from_ltrb(right - width, top + width, right, bottom - width),
    ]
    .into_iter()
    .flatten()
    {
        canvas.fill_rect(side, &paint, Transform::identity(), None);
    }
}

fn lighter(channel: u8) -> u8 {
    channel + (u8::MAX - channel) / 3
}

pub(super) fn free(taken: &[Rect], wanted: Rect) -> bool {
    taken.iter().all(|other| {
        wanted.right() <= other.left()
            || other.right() <= wanted.left()
            || wanted.bottom() <= other.top()
            || other.bottom() <= wanted.top()
    })
}

pub(super) fn name(
    canvas: &mut Pixmap,
    world: &World,
    assets: &Assets,
    region: &Region,
    taken: &mut Vec<Rect>,
    view: impl Fn(&Land) -> View,
    (visible, largest): (Rect, u32),
) {
    let Some(house) = world
        .houses
        .get(region.owner)
        .filter(|house| !house.prefix.is_empty())
    else {
        return;
    };
    let rects: Vec<Rect> = region
        .lands
        .iter()
        .filter_map(|&at| view(&world.lands[at]).rect(&world.lands[at]))
        .filter_map(|rect| rect.intersect(&visible))
        .collect();
    let (mut weight, mut x, mut y) = (0.0, 0.0, 0.0);
    let mut around: Option<Rect> = None;
    for rect in &rects {
        let area = rect.width() * rect.height();
        weight += area;
        x += area * (rect.left() + rect.right()) / 2.0;
        y += area * (rect.top() + rect.bottom()) / 2.0;
        around = match around {
            Some(all) => Rect::from_ltrb(
                all.left().min(rect.left()),
                all.top().min(rect.top()),
                all.right().max(rect.right()),
                all.bottom().max(rect.bottom()),
            ),
            None => Some(*rect),
        };
    }
    let Some(around) = around.filter(|_| weight > 0.0) else {
        return;
    };
    let (x, y) = (x / weight, y / weight);
    let filled = (weight / (around.width() * around.height())).min(1.0);
    let (wide, high) = if rects.len() == 1 {
        (around.width() - 4.0, around.height() - 4.0)
    } else {
        (
            around.width() * filled * 0.8,
            around.height() * filled * 0.5,
        )
    };
    let cell = (2..=largest)
        .rev()
        .find(|&cell| assets.bold.width(&house.prefix, cell) <= wide && (7 * cell) as f32 <= high)
        .unwrap_or(2);
    let style = style(cell, color(tint(house.color.map(lighter), 1.0)));
    let size = (assets.bold.width(&house.prefix, cell), style.cap_height());
    let halo = style.halo_width;
    let shift = size.1 / 2.0 + 21.0;
    let steps = [0.0, 1.0, -1.0, 1.5, -1.5, 2.0, -2.0, 3.0, -3.0];
    let spots = steps
        .map(|step| (x, y + step * shift))
        .into_iter()
        .chain(steps.map(|step| (x + step * shift * 1.6, y)));
    for (x, y) in spots {
        let (left, top) = (x - size.0 / 2.0, y - size.1 / 2.0);
        let Some(rect) = Rect::from_xywh(
            left - halo,
            top - halo,
            size.0 + 2.0 * halo,
            size.1 + 2.0 * halo,
        ) else {
            continue;
        };
        let home = rects.iter().any(|land| {
            (land.left()..=land.right()).contains(&x) && (land.top()..=land.bottom()).contains(&y)
        });
        if home && free(taken, rect) {
            draw_text(canvas, &assets.bold, &house.prefix, (left, top), style);
            taken.push(rect);
            return;
        }
    }
}

fn panel(canvas: &mut Pixmap, world: &World, assets: &Assets) {
    let (gold, text, muted) = (
        color(palette::GOLD),
        color(palette::TEXT),
        color(palette::MUTED),
    );
    write(
        canvas,
        &assets.bold,
        "Territory Map",
        (PANEL_LEFT, 50.0),
        8,
        gold,
    );
    let when = world.as_of.format("%-d %B %Y, %H:%M UTC").to_string();
    write(canvas, &assets.regular, &when, (PANEL_LEFT, 124.0), 4, text);

    let most = world.houses.first().map_or(1, |house| house.lands).max(1);
    let mut y = 180.0;
    let shown = if world.houses.len() == ROWS + 1 {
        ROWS + 1
    } else {
        ROWS
    };
    for house in world.houses.iter().take(shown) {
        let share = (house.lands as f32 / most as f32).max(0.1);
        bar(canvas, y, house.color, share);
        let base = y + (ROW - 6.0 - 28.0) / 2.0;
        let ink = color(tint(house.color, 1.0));
        write(
            canvas,
            &assets.bold,
            &house.prefix,
            (PANEL_LEFT + 24.0, base),
            4,
            ink,
        );
        let count = house.lands.to_string();
        let end = PANEL_RIGHT - 14.0 - assets.regular.width(&count, 4);
        write(canvas, &assets.regular, &count, (end, base), 4, gold);
        let left = PANEL_LEFT + 150.0;
        let cell = fitting(&assets.regular, &house.name, 4, end - left - 20.0);
        write(
            canvas,
            &assets.regular,
            &house.name,
            (left, base),
            cell,
            text,
        );
        y += ROW;
    }
    if let Some(more) = world
        .houses
        .len()
        .checked_sub(shown)
        .filter(|more| *more > 0)
    {
        let more = format!("+{more} more guilds");
        write(
            canvas,
            &assets.regular,
            &more,
            (PANEL_LEFT + 24.0, y + 8.0),
            3,
            muted,
        );
        y += 36.0;
    }

    let mut latest: Vec<&Land> = world
        .lands
        .iter()
        .filter(|land| land.owner.is_some())
        .collect();
    latest.sort_by(|a, b| {
        b.acquired
            .cmp(&a.acquired)
            .then_with(|| a.name.cmp(&b.name))
    });
    y = y.max(1050.0) + 40.0;
    write(
        canvas,
        &assets.bold,
        "Latest captures",
        (PANEL_LEFT, y),
        5,
        gold,
    );
    y += 56.0;
    let right = REALM_AT.0 as f32 - 30.0;
    for land in latest.into_iter().take(CAPTURES) {
        if y + 24.0 > HEIGHT as f32 - 30.0 {
            break;
        }
        let Some(house) = world.house(land) else {
            continue;
        };
        let ink = color(tint(house.color, 1.0));
        write(canvas, &assets.bold, &house.prefix, (PANEL_LEFT, y), 3, ink);
        let held = world.held(land);
        let end = right - assets.regular.width(&held, 3);
        write(canvas, &assets.regular, &held, (end, y), 3, muted);
        let left = PANEL_LEFT + 100.0;
        let cell = fitting(&assets.regular, &land.name, 3, end - left - 16.0);
        write(canvas, &assets.regular, &land.name, (left, y), cell, text);
        y += 38.0;
    }
}

fn write(canvas: &mut Pixmap, face: &Face, words: &str, at: (f32, f32), cell: u32, ink: Color) {
    draw_text(canvas, face, words, at, style(cell, ink));
}

fn fitting(face: &Face, words: &str, largest: u32, room: f32) -> u32 {
    (2..=largest)
        .rev()
        .find(|&cell| face.width(words, cell) <= room)
        .unwrap_or(2)
}

fn bar(canvas: &mut Pixmap, y: f32, ink: [u8; 3], share: f32) {
    let long = (PANEL_RIGHT - PANEL_LEFT) * share;
    let Some(rect) = Rect::from_xywh(PANEL_LEFT, y, long, ROW - 6.0) else {
        return;
    };
    let shader = LinearGradient::new(
        Point::from_xy(PANEL_LEFT, 0.0),
        Point::from_xy(PANEL_LEFT + long, 0.0),
        vec![
            GradientStop::new(0.0, color(tint(ink, 0.42))),
            GradientStop::new(1.0, color(tint(ink, 0.12))),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    );
    if let Some(shader) = shader {
        let paint = Paint {
            shader,
            ..Paint::default()
        };
        canvas.fill_rect(rect, &paint, Transform::identity(), None);
    }
    if let Some(strip) = Rect::from_xywh(PANEL_LEFT, y, 8.0, ROW - 6.0) {
        fill_rect(canvas, strip, tint(ink, 1.0));
    }
}
