use tiny_skia::{
    Color, GradientStop, IntSize, LinearGradient, Paint, Pixmap, Point, Rect, SpreadMode, Transform,
};

use super::super::MapImageError;
use super::super::assets::Assets;
use super::super::glyphs::{Face, TextStyle, draw_text};
use super::super::paint::{fill_rect, stroke_inset};
use super::super::palette::{self, color};
use super::ground::{Area, Ground, NIGHT};
use super::label::Tag;
use super::lands::{territory, web};
use super::{Land, View, World, tint};

pub(super) const WIDTH: u32 = 4000;
pub(super) const HEIGHT: u32 = 3000;

const MAIN: Area = Area {
    left: -2522,
    top: -5740,
    width: 4214,
    height: 5622,
};
const MAIN_WIDTH: u32 = 2248;
const REALM: Area = Area {
    left: -1120,
    top: -6620,
    width: 520,
    height: 880,
};
const REALM_AT: (i32, i32, u32, u32) = (3624, 2430, 276, 468);

const PANEL_LEFT: f32 = 2380.0;
const PANEL_RIGHT: f32 = 3900.0;
const ROW: f32 = 100.0;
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
    for land in &world.lands {
        territory(&mut canvas, world, land, view(land));
    }
    web(&mut canvas, world, view);
    for land in &world.lands {
        let (Some(rect), Some(house)) = (view(land).rect(land), world.house(land)) else {
            continue;
        };
        if land.headquarters {
            stroke_inset(&mut canvas, rect, palette::GOLD, 4.0, 0.0);
        }
        Tag {
            house,
            held: world.held(land),
            crown: land.headquarters.then_some(CROWN),
            largest: 6,
            smallest: 1,
        }
        .draw(&mut canvas, assets, rect, |_| true);
    }
    panel(&mut canvas, world, assets);
    Ok(canvas)
}

fn style(cell: u32, fill: Color) -> TextStyle {
    TextStyle {
        cell,
        fill,
        halo: color(palette::HALO),
        halo_width: (cell / 2).clamp(2, 6) as f32,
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
        (PANEL_LEFT, 100.0),
        16,
        gold,
    );
    let when = world.as_of.format("%-d %B %Y, %H:%M UTC").to_string();
    write(canvas, &assets.regular, &when, (PANEL_LEFT, 248.0), 8, text);

    let most = world.houses.first().map_or(1, |house| house.lands).max(1);
    let mut y = 360.0;
    let shown = if world.houses.len() == ROWS + 1 {
        ROWS + 1
    } else {
        ROWS
    };
    for house in world.houses.iter().take(shown) {
        let share = (house.lands as f32 / most as f32).max(0.1);
        bar(canvas, y, house.ink, share);
        let base = y + (ROW - 12.0 - 56.0) / 2.0;
        let ink = color(tint(house.ink, 1.0));
        write(
            canvas,
            &assets.bold,
            &house.prefix,
            (PANEL_LEFT + 48.0, base),
            8,
            ink,
        );
        let count = house.lands.to_string();
        let end = PANEL_RIGHT - 28.0 - assets.regular.width(&count, 8);
        write(canvas, &assets.regular, &count, (end, base), 8, gold);
        let left = PANEL_LEFT + 300.0;
        let cell = fitting(&assets.regular, &house.name, 8, end - left - 40.0);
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
            (PANEL_LEFT + 48.0, y + 16.0),
            6,
            muted,
        );
        y += 72.0;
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
    y = y.max(2100.0) + 80.0;
    write(
        canvas,
        &assets.bold,
        "Latest captures",
        (PANEL_LEFT, y),
        10,
        gold,
    );
    y += 112.0;
    let right = REALM_AT.0 as f32 - 60.0;
    for land in latest.into_iter().take(CAPTURES) {
        if y + 48.0 > HEIGHT as f32 - 60.0 {
            break;
        }
        let Some(house) = world.house(land) else {
            continue;
        };
        let ink = color(tint(house.ink, 1.0));
        write(canvas, &assets.bold, &house.prefix, (PANEL_LEFT, y), 6, ink);
        let held = world.held(land);
        let end = right - assets.regular.width(&held, 6);
        write(canvas, &assets.regular, &held, (end, y), 6, muted);
        let left = PANEL_LEFT + 200.0;
        let cell = fitting(&assets.regular, &land.name, 6, end - left - 32.0);
        write(canvas, &assets.regular, &land.name, (left, y), cell, text);
        y += 76.0;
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
    let Some(rect) = Rect::from_xywh(PANEL_LEFT, y, long, ROW - 12.0) else {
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
    if let Some(strip) = Rect::from_xywh(PANEL_LEFT, y, 16.0, ROW - 12.0) {
        fill_rect(canvas, strip, tint(ink, 1.0));
    }
}
