//! The terrain tiles on the GPU.
//!
//! The browser decodes a tile's image off the main thread into a premultiplied bitmap whenever
//! a texture has to be built: on arrival, from the download, and for a later renderer (after a
//! lost context) from the browser's cache. The bitmap is uploaded as it is, at most one tile a
//! frame, and closed: neither the download nor a decoded copy outlives its upload, and a tile
//! arriving never stalls a frame with a decode, a read-back through a 2D canvas or a copy
//! through WebAssembly memory.
//!
//! A high-quality tile with a palette (see [`crate::tile_palettes`]) keeps its full resolution
//! as one byte a texel: palette indices, which a GPU pass finds from the decoded colours, plus
//! the RGBA mip levels from 2 down. The tile shader takes level 1 from the indices as the mip
//! chain would make it. That is the same terrain at every zoom in under a third of the memory
//! of a full RGBA chain, which other tiles (the low-quality placeholders) keep. The main
//! tiles keep theirs together, in an atlas laid out like the world (see
//! [`crate::terrain_layout`]), so they are drawn in one call rather than one each. A tile
//! keeps its texture until a better one has been built.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use web_sys::{ImageBitmap, ImageBitmapOptions, PremultiplyAlpha};

use sequoia_shared::MAP_TILES;

use super::DrawStats;
use super::gl::{self, Buffer, Device, Gl, Program, Texture};
use crate::frame::InitError;
use crate::terrain_layout::{AtlasLayout, CELL, CELL_LEVEL, atlas_layout};
use crate::tile_palettes::{self, PALETTE_LEN};
use crate::tiles::{LoadedTile, TileQuality, fetch_blob};

/// Decodes in flight at once. Each holds a decoded tile, up to 8 MB, until it is uploaded,
/// and uploads go one a frame: two keep that going without holding more.
const MAX_DECODES: usize = 2;

/// Where a tile's decode stands.
enum Decode {
    Pending,
    Ready(TileQuality, ImageBitmap),
    /// The browser could not decode it; not retried at this quality.
    Failed(TileQuality),
}

type DecodeSlot = Rc<RefCell<Decode>>;

struct Tile {
    quality: TileQuality,
    rect: [f32; 4],
    image: Image,
}

enum Image {
    Rgba(Texture),
    Palette {
        index: Texture,
        palette: Texture,
        coarse: Texture,
    },
    Atlas,
}

struct WorldAtlas {
    layout: AtlasLayout,
    index: Texture,
    coarse: Texture,
    palettes: Texture,
    cells: Texture,
}

impl WorldAtlas {
    fn new(gl: &Gl, layout: AtlasLayout) -> Option<Self> {
        let (w, h) = layout.size;
        Some(Self {
            index: Texture::new(gl, layout.size, Gl::R8, 1)?,
            coarse: Texture::new(gl, (w >> 2, h >> 2), Gl::RGBA8, CELL_LEVEL - 1)?,
            palettes: Texture::new(
                gl,
                (PALETTE_LEN as u32, layout.members.len() as u32),
                Gl::RGBA8,
                1,
            )?,
            cells: Texture::new(gl, layout.cells(), Gl::R8, 1)?,
            layout,
        })
    }

    fn set_cells(&self, rect: [u32; 4], value: u8) {
        let [x, y, w, h] = rect.map(|v| v / CELL);
        self.cells
            .write((x, y), (w, h), Gl::RED, &vec![value; (w * h) as usize]);
    }
}

pub(super) struct Terrain {
    rgba: Program,
    palette: Program,
    world: Program,
    index_pass: Program,
    rect: Buffer,
    atlas: Option<WorldAtlas>,
    textures: HashMap<usize, Tile>,
    decodes: HashMap<usize, DecodeSlot>,
    failed: HashMap<usize, TileQuality>,
    signature: Option<u64>,
    pub revision: u64,
}

impl Terrain {
    pub fn new(device: &Device) -> Result<Self, InitError> {
        let gl = &device.gl;
        let atlas = atlas_layout(MAP_TILES)
            .filter(|layout| layout.size.0 <= device.max_side && layout.size.1 <= device.max_side)
            .and_then(|layout| WorldAtlas::new(gl, layout));
        Ok(Self {
            rgba: Program::new(gl, gl::TILE_VS_MAIN, gl::TILE_FS_MAIN)?,
            palette: Program::new(gl, gl::TILE_PALETTE_VS_MAIN, gl::TILE_PALETTE_FS_MAIN)?,
            world: Program::new(gl, gl::TERRAIN_ATLAS_VS_MAIN, gl::TERRAIN_ATLAS_FS_MAIN)?,
            index_pass: Program::new(gl, gl::TILE_INDEX_VS_MAIN, gl::TILE_INDEX_FS_MAIN)?,
            rect: Buffer::uniform(gl, &[0f32; 4])?,
            atlas,
            textures: HashMap::new(),
            decodes: HashMap::new(),
            failed: HashMap::new(),
            signature: None,
            revision: 0,
        })
    }

    fn quality(&self, id: usize) -> Option<TileQuality> {
        self.textures.get(&id).map(|t| t.quality)
    }

    pub fn sync(&mut self, device: &Device, tiles: &[LoadedTile]) -> bool {
        let signature = signature(tiles);
        if self.signature != Some(signature) {
            self.signature = Some(signature);
            let present = |id: &usize| tiles.iter().any(|tile| tile.id == *id);

            let before = self.textures.len();
            self.textures.retain(|id, tile| {
                if present(id) {
                    return true;
                }
                if let Image::Atlas = tile.image
                    && let Some(atlas) = &self.atlas
                    && let Some(rect) = atlas.layout.members[*id]
                {
                    atlas.set_cells(rect, 0);
                }
                false
            });
            self.decodes.retain(|id, slot| present(id) || release(slot));
            self.failed.retain(|id, _| present(id));
            if before != self.textures.len() {
                self.revision = self.revision.wrapping_add(1);
            }
        }

        // Settle decodes, then start new ones up to the limit, in load order (nearest the
        // first view first). A decoded tile waiting for its upload counts: it holds its image.
        let mut decoding = 0;
        let failed = &mut self.failed;
        self.decodes.retain(|id, slot| match &*slot.borrow() {
            Decode::Pending | Decode::Ready(..) => {
                decoding += 1;
                true
            }
            Decode::Failed(quality) => {
                failed.insert(*id, *quality);
                false
            }
        });
        let mut waiting = false;
        for tile in tiles {
            let have = self.quality(tile.id);
            if have.is_some_and(|have| have >= tile.quality)
                || self.decodes.contains_key(&tile.id)
                || self.failed.get(&tile.id) == Some(&tile.quality)
            {
                continue;
            }
            if decoding >= MAX_DECODES {
                waiting = true;
                break;
            }
            self.decodes.insert(tile.id, decode(tile));
            decoding += 1;
        }

        let ready = tiles.iter().find(|tile| {
            self.decodes
                .get(&tile.id)
                .is_some_and(|slot| matches!(*slot.borrow(), Decode::Ready(..)))
        });
        if let Some(tile) = ready
            && let Some(slot) = self.decodes.remove(&tile.id)
            && let Decode::Ready(quality, bitmap) = slot.replace(Decode::Pending)
        {
            if self.quality(tile.id).is_none_or(|have| have < quality) {
                if let Some(image) = self.build(device, tile.id, quality, &bitmap) {
                    self.textures.insert(
                        tile.id,
                        Tile {
                            quality,
                            rect: tile_rect(tile),
                            image,
                        },
                    );
                    self.revision = self.revision.wrapping_add(1);
                } else {
                    self.failed.insert(tile.id, quality);
                }
            }
            bitmap.close();
        }
        waiting || !self.decodes.is_empty()
    }

    fn build(
        &self,
        device: &Device,
        id: usize,
        quality: TileQuality,
        bitmap: &ImageBitmap,
    ) -> Option<Image> {
        let gl = &device.gl;
        let (w, h) = (bitmap.width(), bitmap.height());
        let levels = w.max(h).ilog2() + 1;
        let full = Texture::new(gl, (w, h), Gl::RGBA8, levels)?;
        gl.tex_sub_image_2d_with_u32_and_u32_and_image_bitmap(
            Gl::TEXTURE_2D,
            0,
            0,
            0,
            Gl::RGBA,
            Gl::UNSIGNED_BYTE,
            bitmap,
        )
        .ok()?;
        gl.generate_mipmap(Gl::TEXTURE_2D);

        let Some(colours) =
            tile_palettes::palette(id).filter(|_| quality == TileQuality::High && levels > 2)
        else {
            return Some(Image::Rgba(full));
        };
        let row = (PALETTE_LEN as u32, 1);
        let palette = Texture::new(gl, row, Gl::RGBA8, 1)?;
        palette.write((0, 0), row, Gl::RGBA, colours)?;
        if let Some(atlas) = &self.atlas
            && let Some(rect) = atlas.layout.members.get(id).copied().flatten()
            && rect[2..] == [w, h]
        {
            self.encode(device, &full, &palette, &atlas.index, rect);
            copy_levels(device, &full, &atlas.coarse, rect, CELL_LEVEL);
            atlas
                .palettes
                .write((0, id as u32), row, Gl::RGBA, colours)?;
            atlas.set_cells(rect, id as u8 + 1);
            return Some(Image::Atlas);
        }
        let rect = [0, 0, w, h];
        let index = Texture::new(gl, (w, h), Gl::R8, 1)?;
        self.encode(device, &full, &palette, &index, rect);
        let coarse = Texture::new(
            gl,
            ((w >> 2).max(1), (h >> 2).max(1)),
            Gl::RGBA8,
            levels - 2,
        )?;
        copy_levels(device, &full, &coarse, rect, levels - 1);
        Some(Image::Palette {
            index,
            palette,
            coarse,
        })
    }

    fn encode(
        &self,
        device: &Device,
        full: &Texture,
        palette: &Texture,
        index: &Texture,
        rect: [u32; 4],
    ) {
        let gl = &device.gl;
        let [x, y, w, h] = rect.map(|v| v as i32);
        device.target(index, 0);
        gl.viewport(x, y, w, h);
        gl.disable(Gl::BLEND);
        self.index_pass.bind();
        self.rect.write(&[x, y, 0, 0]);
        self.rect.bind(0);
        full.bind(0);
        palette.bind(1);
        gl.bind_vertex_array(None);
        gl.draw_arrays(Gl::TRIANGLES, 0, 3);
    }

    pub fn draw(
        &self,
        device: &Device,
        tiles: &[LoadedTile],
        visible: impl Fn([f32; 4]) -> bool,
        stats: &mut DrawStats,
    ) {
        device.blend(Gl::ONE);
        let mut drew_atlas = false;
        self.rect.bind(1);
        for tile in tiles {
            let Some(tile) = self.textures.get(&tile.id) else {
                continue;
            };
            let rect = match &tile.image {
                Image::Atlas => {
                    let Some(atlas) = self.atlas.as_ref().filter(|_| !drew_atlas) else {
                        continue;
                    };
                    drew_atlas = true;
                    self.world.bind();
                    atlas.index.bind(0);
                    atlas.coarse.bind(1);
                    atlas.palettes.bind(2);
                    atlas.cells.bind(3);
                    let (x, y) = atlas.layout.origin;
                    let (w, h) = atlas.layout.size;
                    [x as f32, y as f32, w as f32, h as f32]
                }
                _ if !visible(tile.rect) => continue,
                Image::Rgba(full) => {
                    self.rgba.bind();
                    full.bind(0);
                    tile.rect
                }
                Image::Palette {
                    index,
                    palette,
                    coarse,
                } => {
                    self.palette.bind();
                    index.bind(0);
                    palette.bind(1);
                    coarse.bind(2);
                    tile.rect
                }
            };
            stats.bytes_uploaded += self.rect.write(&rect);
            device.quad();
            stats.tile_draw();
        }
        device.blend(Gl::SRC_ALPHA);
    }
}

fn copy_levels(device: &Device, full: &Texture, coarse: &Texture, rect: [u32; 4], last: u32) {
    coarse.bind(0);
    for level in 2..=last {
        let [x, y, w, h] = rect.map(|v| (v >> level) as i32);
        device.target(full, level);
        device.gl.copy_tex_sub_image_2d(
            Gl::TEXTURE_2D,
            level as i32 - 2,
            x,
            y,
            0,
            0,
            w.max(1),
            h.max(1),
        );
    }
}

/// Frees a decoded bitmap that will not be uploaded; false, for `retain`.
fn release(slot: &DecodeSlot) -> bool {
    if let Decode::Ready(_, bitmap) = &*slot.borrow() {
        bitmap.close();
    }
    false
}

/// World x, z, width and height; tile bounds are inclusive.
fn tile_rect(tile: &LoadedTile) -> [f32; 4] {
    let x1 = tile.x1.min(tile.x2) as f32;
    let z1 = tile.z1.min(tile.z2) as f32;
    let width = (tile.x1.max(tile.x2) - tile.x1.min(tile.x2) + 1) as f32;
    let height = (tile.z1.max(tile.z2) - tile.z1.min(tile.z2) + 1) as f32;
    [x1, z1, width, height]
}

/// Starts the browser decoding `tile` into a premultiplied bitmap: the image as downloaded,
/// the first time, and afterwards the browser's cached copy.
fn decode(tile: &LoadedTile) -> DecodeSlot {
    let quality = tile.quality;
    let slot = Rc::new(RefCell::new(Decode::Pending));
    let downloaded = tile.image.lock().ok().and_then(|mut image| image.take());
    let src = tile.src.clone();
    let target = Rc::downgrade(&slot);
    wasm_bindgen_futures::spawn_local(async move {
        let image = match downloaded {
            Some(image) => Some(image),
            None => fetch_blob(&src).await,
        };
        let options = ImageBitmapOptions::new();
        options.set_premultiply_alpha(PremultiplyAlpha::Premultiply);
        let promise = image.and_then(|image| {
            web_sys::window()?
                .create_image_bitmap_with_blob_and_image_bitmap_options(&image, &options)
                .ok()
        });
        let decoded = match promise {
            Some(promise) => wasm_bindgen_futures::JsFuture::from(promise)
                .await
                .ok()
                .and_then(|bitmap| bitmap.dyn_into::<ImageBitmap>().ok()),
            None => None,
        };
        match (target.upgrade(), decoded) {
            (Some(slot), Some(bitmap)) => *slot.borrow_mut() = Decode::Ready(quality, bitmap),
            (Some(slot), None) => *slot.borrow_mut() = Decode::Failed(quality),
            // The tile went, or the renderer did, while it decoded.
            (None, Some(bitmap)) => bitmap.close(),
            (None, None) => {}
        }
    });
    slot
}

/// Identifies a tile set by id and quality, in load order.
fn signature(tiles: &[LoadedTile]) -> u64 {
    tiles.iter().fold(0u64, |acc, tile| {
        let quality_bits = match tile.quality {
            TileQuality::Low => 1u64,
            TileQuality::High => 2u64,
        };
        acc.wrapping_mul(1_099_511_628_211)
            .wrapping_add(((tile.id as u64) << 2) ^ quality_bits)
    })
}
