use tiny_skia::{ColorU8, Pixmap, Rect};

use super::super::assets::Assets;
use super::super::glyphs::{CAP_CELLS, Face, TextStyle, draw_text};
use super::super::paint::draw_crown;
use super::super::palette::{self, color};
use super::{House, tint};

const MARGIN: f32 = 2.0;

pub(super) struct Words<'a> {
    pub(super) text: String,
    pub(super) face: &'a Face,
    pub(super) cell: u32,
    pub(super) ink: ColorU8,
}

pub(super) struct Label<'a> {
    pub(super) crown: Option<u32>,
    pub(super) lines: Vec<Words<'a>>,
}

impl Words<'_> {
    fn halo(&self) -> f32 {
        self.cell.min(2) as f32
    }

    fn width(&self) -> f32 {
        self.face.width(&self.text, self.cell) + 2.0 * self.halo()
    }

    fn height(&self) -> f32 {
        (CAP_CELLS * self.cell) as f32 + 2.0 * self.halo()
    }
}

impl Label<'_> {
    pub(super) fn size(&self) -> (f32, f32) {
        let crown = self.crown.unwrap_or(0) as f32;
        let wide = self.lines.iter().map(Words::width).fold(crown, f32::max);
        let high = self.lines.iter().map(Words::height).sum::<f32>() + crown;
        let below = self.lines.last().map_or(0.0, |line| {
            (line.face.descent(&line.text, line.cell) - line.halo()).max(0.0)
        });
        (wide, high + self.gaps() + below)
    }

    fn gaps(&self) -> f32 {
        let parts = self.lines.len() + usize::from(self.crown.is_some());
        parts.saturating_sub(1) as f32 * 2.0
    }

    pub(super) fn within(&self, room: Rect, free: impl Fn(Rect) -> bool) -> Option<Rect> {
        let (wide, high) = self.size();
        let (spare_x, spare_y) = (
            (room.width() - wide) / 2.0 - MARGIN,
            (room.height() - high) / 2.0 - MARGIN,
        );
        if spare_x < 0.0 || spare_y < 0.0 {
            return None;
        }
        let (x, y) = (
            (room.left() + room.right()) / 2.0,
            (room.top() + room.bottom()) / 2.0,
        );
        for down in [0.0, 0.34, -0.34, 0.67, -0.67, 1.0, -1.0] {
            for side in [0.0, 0.5, -0.5, 1.0, -1.0] {
                let spot = Rect::from_xywh(
                    (x + side * spare_x - wide / 2.0).round(),
                    (y + down * spare_y - high / 2.0).round(),
                    wide,
                    high,
                );
                if let Some(spot) = spot.filter(|spot| free(*spot)) {
                    return Some(spot);
                }
            }
        }
        None
    }

    pub(super) fn draw(&self, canvas: &mut Pixmap, assets: &Assets, at: Rect) {
        let middle = (at.left() + at.right()) / 2.0;
        let mut top = at.top();
        if let Some(size) = self.crown {
            let left = (middle - size as f32 / 2.0).round();
            draw_crown(canvas, &assets.crown, (left, top), size);
            top += size as f32 + 2.0;
        }
        for line in &self.lines {
            let style = TextStyle {
                cell: line.cell,
                fill: color(line.ink),
                halo: color(palette::HALO),
                halo_width: line.halo(),
            };
            let left = middle - line.face.width(&line.text, line.cell) / 2.0;
            draw_text(
                canvas,
                line.face,
                &line.text,
                (left, top + line.halo()),
                style,
            );
            top += line.height() + 2.0;
        }
    }
}

pub(super) struct Tag<'a> {
    pub(super) house: &'a House,
    pub(super) held: String,
    pub(super) crown: Option<u32>,
    pub(super) largest: u32,
    pub(super) smallest: u32,
}

impl Tag<'_> {
    pub(super) fn draw(
        &self,
        canvas: &mut Pixmap,
        assets: &Assets,
        room: Rect,
        free: impl Fn(Rect) -> bool,
    ) -> Option<Rect> {
        let crowns = [self.crown, None];
        for crown in &crowns[usize::from(self.crown.is_none())..] {
            for timed in [true, false] {
                let least = if timed { 2 } else { self.smallest };
                for cell in (least..=self.largest).rev() {
                    let label = self.label(assets, cell, timed, *crown);
                    if let Some(spot) = label.within(room, &free) {
                        label.draw(canvas, assets, spot);
                        return Some(spot);
                    }
                }
            }
        }
        None
    }

    fn label<'a>(
        &self,
        assets: &'a Assets,
        cell: u32,
        timed: bool,
        crown: Option<u32>,
    ) -> Label<'a> {
        let mut lines = vec![Words {
            text: self.house.prefix.clone(),
            face: &assets.bold,
            cell,
            ink: tint(self.house.ink, 1.0),
        }];
        if timed {
            lines.push(Words {
                text: self.held.clone(),
                face: &assets.regular,
                cell: (cell - 1).max(2),
                ink: palette::HELD,
            });
        }
        Label { crown, lines }
    }
}

pub(super) fn wrapped(name: &str, face: &Face, cell: u32, room: f32) -> Option<Vec<String>> {
    let mut lines: Vec<String> = Vec::new();
    for word in name.split_whitespace() {
        if face.width(word, cell) > room {
            return None;
        }
        match lines.last_mut() {
            Some(line) if face.width(&format!("{line} {word}"), cell) <= room => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    Some(lines)
}
