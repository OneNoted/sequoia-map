use tiny_skia::{ColorU8, LineCap, PathBuilder, Pixmap, Rect, Stroke, StrokeDash, Transform};

use super::super::paint::{fill_rect, solid_paint, stroke_inset};
use super::super::palette;
use super::{Land, View, World, tint};

const FILL: f32 = 0.4;
const EDGE: f32 = 0.92;
const EDGE_BLOCKS: f32 = 4.0;
const WHITE: [u8; 3] = [255, 255, 255];

pub(super) type Line = ((f32, f32), (f32, f32));

pub(super) fn territory(canvas: &mut Pixmap, world: &World, land: &Land, view: View) {
    let Some(rect) = view.rect(land) else {
        return;
    };
    let edge = (EDGE_BLOCKS * view.scale).clamp(2.0, 3.0);
    let Some(house) = world.house(land) else {
        stroke_inset(canvas, rect, palette::UNCLAIMED, edge, 0.0);
        return;
    };
    fill_rect(canvas, rect, tint(house.color, FILL));
    stroke_inset(canvas, rect, tint(house.color, EDGE), edge, 0.0);
}

pub(super) fn stroke(
    canvas: &mut Pixmap,
    (from, to): Line,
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
        let paint = solid_paint(ink);
        canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

pub(super) fn web(canvas: &mut Pixmap, world: &World, view: impl Fn(&Land) -> View) {
    for (at, land) in world.lands.iter().enumerate() {
        for &other in land.links.iter().filter(|&&other| other > at) {
            let to = &world.lands[other];
            if view(land) != view(to) {
                continue;
            }
            let ends = (view(land).centre(land), view(to).centre(to));
            stroke(canvas, ends, tint(WHITE, 0.1), 3.0, None);
            stroke(canvas, ends, tint(WHITE, 0.14), 1.2, None);
        }
    }
}

pub(super) fn meets(rect: Rect, (from, to): Line) -> bool {
    (0..=64).any(|step| {
        let share = step as f32 / 64.0;
        let (x, y) = (
            from.0 + (to.0 - from.0) * share,
            from.1 + (to.1 - from.1) * share,
        );
        (rect.left()..rect.right()).contains(&x) && (rect.top()..rect.bottom()).contains(&y)
    })
}

pub(super) fn apart(a: Rect, b: Rect) -> bool {
    a.right() <= b.left() || b.right() <= a.left() || a.bottom() <= b.top() || b.bottom() <= a.top()
}

pub(super) fn leaving(rect: Rect, to: (f32, f32)) -> (f32, f32) {
    let (x, y) = (
        (rect.left() + rect.right()) / 2.0,
        (rect.top() + rect.bottom()) / 2.0,
    );
    let (dx, dy) = (to.0 - x, to.1 - y);
    let share = (rect.width() / 2.0 / dx.abs().max(0.01))
        .min(rect.height() / 2.0 / dy.abs().max(0.01))
        .min(1.0);
    (x + dx * share, y + dy * share)
}
