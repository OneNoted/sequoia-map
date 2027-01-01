use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Mutex;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use sequoia_shared::MAP_TILES;
use tiny_skia::{IntSize, Pixmap, PixmapPaint, Transform};

use super::super::MapImageError;
use super::super::assets::read_webp;
use super::overview;

pub(super) const NIGHT: [u8; 3] = [9, 11, 18];
const COLOUR: f32 = 0.55;
const LIGHT: f32 = 0.52;
const WHOLE: Area = Area {
    left: -2560,
    top: -6656,
    width: 4608,
    height: 6656,
};

pub(super) struct Ground {
    tiles: PathBuf,
    overview: Mutex<Option<File>>,
    whole: Mutex<Option<File>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Area {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) width: i32,
    pub(super) height: i32,
}

struct Sheet {
    width: usize,
    pixels: Vec<u8>,
}

impl Ground {
    pub(super) fn new(tiles: PathBuf) -> Self {
        Self {
            tiles,
            overview: Mutex::new(None),
            whole: Mutex::new(None),
        }
    }

    pub(super) fn overview(&self) -> Result<Pixmap, MapImageError> {
        let size =
            IntSize::from_wh(overview::WIDTH, overview::HEIGHT).ok_or(MapImageError::Canvas)?;
        let mut slot = super::super::lock(&self.overview);
        if let Some(file) = slot.as_ref() {
            let mut pixels = vec![0; (size.width() * size.height() * 4) as usize];
            file.read_exact_at(&mut pixels, 0)?;
            return Pixmap::from_vec(pixels, size).ok_or(MapImageError::Canvas);
        }
        let canvas = overview::ground(self)?;
        let file = tempfile::tempfile()?;
        file.write_all_at(canvas.data(), 0)?;
        *slot = Some(file);
        Ok(canvas)
    }

    pub(super) fn prepare(&self) -> Result<(), MapImageError> {
        self.overview()?;
        self.close(
            Area {
                width: 1,
                height: 1,
                ..WHOLE
            },
            (1, 1),
        )
        .map(drop)
    }

    pub(super) fn close(&self, area: Area, size: (u32, u32)) -> Result<Pixmap, MapImageError> {
        let mut slot = super::super::lock(&self.whole);
        let file = match slot.take() {
            Some(file) => file,
            None => self.unrolled()?,
        };
        let sheet = cut(&file, area);
        *slot = Some(file);
        drop(slot);
        scaled(&sheet?, size)
    }

    fn unrolled(&self) -> Result<File, MapImageError> {
        let file = tempfile::tempfile()?;
        for tile in MAP_TILES {
            let image = read_webp(&self.tiles.join(tile.file))?;
            let wide = image.width as usize;
            for (row, pixels) in image.pixels.chunks_exact(wide * image.channels).enumerate() {
                let at = offset(tile.x1, tile.z1 + row as i32);
                let mut line = vec![0; wide * 3];
                if image.channels == 4 {
                    file.read_at(&mut line, at)?;
                }
                for (to, from) in line
                    .chunks_exact_mut(3)
                    .zip(pixels.chunks_exact(image.channels))
                {
                    if let Some(colour) = graded(from) {
                        to.copy_from_slice(&colour);
                    } else if to == [0, 0, 0] {
                        to.copy_from_slice(&NIGHT);
                    }
                }
                file.write_all_at(&line, at)?;
            }
        }
        Ok(file)
    }

    pub(super) fn place(
        &self,
        canvas: &mut Pixmap,
        area: Area,
        (x, y, width, height): (i32, i32, u32, u32),
    ) -> Result<(), MapImageError> {
        let (wide, high) = (area.width / 2, area.height / 2);
        let mut sheet = Sheet {
            width: wide as usize,
            pixels: NIGHT.repeat((wide * high) as usize),
        };
        for tile in MAP_TILES {
            let (left, top) = ((tile.x1 - area.left) / 2, (tile.z1 - area.top) / 2);
            if left >= wide || top >= high || tile.x2 < area.left || tile.z2 < area.top {
                continue;
            }
            let image = read_webp(&self.tiles.join("lq").join(tile.file))?;
            let first = (-left).max(0);
            let last = (image.width as i32).min(wide - left);
            for row in (-top).max(0)..(image.height as i32).min(high - top) {
                let from = (row * image.width as i32 + first) as usize * image.channels;
                let to = ((top + row) * wide + left + first) as usize * 3;
                let count = (last - first).max(0) as usize;
                for (to, from) in sheet.pixels[to..to + count * 3]
                    .chunks_exact_mut(3)
                    .zip(image.pixels[from..].chunks_exact(image.channels))
                {
                    if let Some(colour) = graded(from) {
                        to.copy_from_slice(&colour);
                    }
                }
            }
        }
        canvas.draw_pixmap(
            x,
            y,
            scaled(&sheet, (width, height))?.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
        Ok(())
    }
}

fn offset(x: i32, z: i32) -> u64 {
    (i64::from(z - WHOLE.top) * i64::from(WHOLE.width) + i64::from(x - WHOLE.left)) as u64 * 3
}

fn cut(file: &File, area: Area) -> Result<Sheet, MapImageError> {
    let wide = area.width as usize * 3;
    let mut pixels = NIGHT.repeat((area.width * area.height) as usize);
    let left = area.left.max(WHOLE.left);
    let right = (area.left + area.width).min(WHOLE.left + WHOLE.width);
    for (row, line) in pixels.chunks_exact_mut(wide).enumerate() {
        let z = area.top + row as i32;
        if left >= right || !(WHOLE.top..WHOLE.top + WHOLE.height).contains(&z) {
            continue;
        }
        let from = (left - area.left) as usize * 3;
        let to = (right - area.left) as usize * 3;
        file.read_exact_at(&mut line[from..to], offset(left, z))?;
    }
    for pixel in pixels.chunks_exact_mut(3) {
        if pixel == [0, 0, 0] {
            pixel.copy_from_slice(&NIGHT);
        }
    }
    Ok(Sheet {
        width: area.width as usize,
        pixels,
    })
}

fn graded(pixel: &[u8]) -> Option<[u8; 3]> {
    if pixel.get(3).is_some_and(|alpha| *alpha < 128) {
        return None;
    }
    let [r, g, b] = [pixel[0], pixel[1], pixel[2]].map(f32::from);
    let grey = 0.299 * r + 0.587 * g + 0.114 * b;
    let channel = |value: f32, night: u8| {
        let muted = grey + (value - grey) * COLOUR;
        (f32::from(night) * 0.8 + muted * LIGHT).clamp(1.0, 255.0) as u8
    };
    Some([
        channel(r, NIGHT[0]),
        channel(g, NIGHT[1]),
        channel(b, NIGHT[2]),
    ])
}

fn scaled(sheet: &Sheet, (width, height): (u32, u32)) -> Result<Pixmap, MapImageError> {
    let problem = |error: &dyn std::fmt::Display| MapImageError::Resample {
        file: "board",
        message: error.to_string(),
    };
    let high = sheet.pixels.len() / 3 / sheet.width;
    let view = ImageRef::new(
        sheet.width as u32,
        high as u32,
        &sheet.pixels,
        PixelType::U8x3,
    )
    .map_err(|error| problem(&error))?;
    let mut target = Image::new(width, height, PixelType::U8x3);
    Resizer::new()
        .resize(
            &view,
            &mut target,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)),
        )
        .map_err(|error| problem(&error))?;
    let mut pixels = vec![u8::MAX; (width * height * 4) as usize];
    for (to, from) in pixels
        .chunks_exact_mut(4)
        .zip(target.buffer().chunks_exact(3))
    {
        to[..3].copy_from_slice(from);
    }
    IntSize::from_wh(width, height)
        .and_then(|size| Pixmap::from_vec(pixels, size))
        .ok_or(MapImageError::Canvas)
}
