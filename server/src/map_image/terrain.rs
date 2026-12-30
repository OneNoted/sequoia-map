//! Terrain base layer, resampled from the bundled one-block-per-pixel source tiles.

use std::path::Path;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use sequoia_shared::{MAP_TILES, MapTile};
use tiny_skia::{IntSize, Pixmap, PixmapPaint, Transform};

use super::MapImageError;
use super::assets::{premultiplied, read_webp};
use super::frame::Frame;
use super::palette;

type PlacedTile = (i32, i32, Pixmap);

pub(super) fn compose(tiles: &Path, frame: Frame) -> Result<Pixmap, MapImageError> {
    let mut canvas = Pixmap::new(frame.width(), frame.height()).ok_or(MapImageError::Canvas)?;
    canvas.fill(palette::color(palette::BACKGROUND));
    for band in MAP_TILES.chunks(3) {
        std::thread::scope(|scope| {
            let tiles = band
                .iter()
                .map(|tile| scope.spawn(move || place(&mut Resizer::new(), tiles, tile, frame)))
                .collect::<Vec<_>>();
            for tile in tiles {
                let (left, top, pixmap) = tile.join().map_err(|_| MapImageError::Canvas)??;
                canvas.draw_pixmap(
                    left,
                    top,
                    pixmap.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
            Ok::<_, MapImageError>(())
        })?;
    }
    Ok(canvas)
}

fn place(
    resizer: &mut Resizer,
    tiles: &Path,
    tile: &MapTile,
    frame: Frame,
) -> Result<PlacedTile, MapImageError> {
    let (left, top) = frame.grid_pixel(tile.x1, tile.z1);
    let (right, bottom) = frame.grid_pixel(tile.x2 + 1, tile.z2 + 1);
    let resampled = resample(resizer, tiles, tile, (right - left, bottom - top))?;
    Ok((
        i32::try_from(left).map_err(|_| MapImageError::Canvas)?,
        i32::try_from(top).map_err(|_| MapImageError::Canvas)?,
        resampled,
    ))
}

fn resample(
    resizer: &mut Resizer,
    tiles: &Path,
    tile: &MapTile,
    (width, height): (i64, i64),
) -> Result<Pixmap, MapImageError> {
    let size = u32::try_from(width)
        .ok()
        .zip(u32::try_from(height).ok())
        .and_then(|(width, height)| IntSize::from_wh(width, height))
        .ok_or(MapImageError::Canvas)?;
    let source = read_webp(&tiles.join(tile.file))?;
    let pixel_type = if source.channels == 4 {
        PixelType::U8x4
    } else {
        PixelType::U8x3
    };
    let resample_error = |error: &dyn std::fmt::Display| MapImageError::Resample {
        file: tile.file,
        message: error.to_string(),
    };
    let view = ImageRef::new(source.width, source.height, &source.pixels, pixel_type)
        .map_err(|error| resample_error(&error))?;
    let mut target = Image::new(size.width(), size.height(), pixel_type);
    resizer
        .resize(
            &view,
            &mut target,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3)),
        )
        .map_err(|error| resample_error(&error))?;
    let channels = source.channels;
    // Release the decoded tile before allocating its premultiplied copy: with several workers
    // the terrain phase otherwise holds three tile-sized buffers per worker.
    drop(source);
    let pixels = premultiplied(target.buffer(), channels);
    Pixmap::from_vec(pixels, size).ok_or(MapImageError::Canvas)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../client/public/tiles");

    /// Mean of each colour channel over premultiplied RGBA pixels.
    fn mean_colour(rgba: &[u8]) -> [f64; 3] {
        let pixels = (rgba.len() / 4) as f64;
        std::array::from_fn(|channel| {
            rgba.chunks_exact(4)
                .map(|pixel| f64::from(pixel[channel]))
                .sum::<f64>()
                / pixels
        })
    }

    #[test]
    fn resampled_terrain_keeps_the_source_tile_colours() {
        // The website draws the bundled tiles unchanged; exports must not dim or desaturate them.
        let tiles = Path::new(TILES);
        let tile = MAP_TILES
            .iter()
            .find(|tile| tile.file == "main-2-2.webp")
            .expect("central tile");
        let source = read_webp(&tiles.join(tile.file)).expect("source tile");
        let expected = mean_colour(&premultiplied(&source.pixels, source.channels));

        let (_, _, resampled) =
            place(&mut Resizer::new(), tiles, tile, Frame::for_width(800)).expect("tile");
        let actual = mean_colour(resampled.data());

        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!(
                (actual - expected).abs() <= 2.0,
                "resampled {actual:.1}, source {expected:.1}"
            );
        }
    }

    #[test]
    fn parallel_composition_matches_drawing_in_table_order() {
        let tiles = Path::new(TILES);
        let frame = Frame::for_width(800);

        let parallel = compose(tiles, frame).expect("parallel terrain");

        let mut sequential = Pixmap::new(frame.width(), frame.height()).expect("canvas");
        sequential.fill(palette::color(palette::BACKGROUND));
        let mut resizer = Resizer::new();
        for tile in MAP_TILES {
            let (left, top, pixmap) = place(&mut resizer, tiles, tile, frame).expect("tile");
            sequential.draw_pixmap(
                left,
                top,
                pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        assert!(parallel.data() == sequential.data());
    }
}
