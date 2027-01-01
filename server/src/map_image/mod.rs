//! Public territory-map images rendered from the live snapshot.
//!
//! [`MapScene`] captures what an image shows; [`MapImages`] turns a scene into PNG or WebP
//! bytes. Rendering runs on Tokio's blocking pool one image at a time behind a short bounded
//! queue, and the latest encoded image per format and width is cached.
//!
mod assets;
pub mod board;
mod encode;
mod frame;
mod glyphs;
mod paint;
mod palette;
mod scene;
mod terrain;

use std::collections::VecDeque;
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use tokio::sync::Semaphore;

pub use assets::AssetError;
pub use scene::MapScene;

use crate::asset_version::{asset_content_version, source_commit};
use assets::Assets;
use frame::Frame;

pub const DEFAULT_WIDTH: u32 = MAX_WIDTH;
pub const MIN_WIDTH: u32 = 800;
pub const MAX_WIDTH: u32 = 4096;

const RENDER_CONCURRENCY: usize = 1;
/// Requests that may hold or wait for a render before new ones are turned away.
const RENDER_QUEUE: usize = 10;
const DOWNLOAD_CHUNK: usize = 64 * 1024;
const ENCODED_CACHE_ENTRIES: usize = 4;
const ENCODED_CACHE_BYTES: usize = 48 * 1024 * 1024;

/// An output codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    /// Lossless and large; for archiving or further editing.
    Png,
    /// Lossy and compact; a fallback for attachments exceeding the PNG byte budget.
    Webp,
    /// Full-resolution PNG with bounded RGB precision reduction for Discord delivery.
    CompactPng,
}

impl ImageFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png | Self::CompactPng => "image/png",
            Self::Webp => "image/webp",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png | Self::CompactPng => "png",
            Self::Webp => "webp",
        }
    }
}

/// A validated image request: codec and exact pixel width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageSpec {
    format: ImageFormat,
    width: u32,
}

/// A requested width outside [`MIN_WIDTH`]..=[`MAX_WIDTH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("width must be a whole number of pixels from {MIN_WIDTH} to {MAX_WIDTH}")]
pub struct InvalidWidth;

impl ImageSpec {
    /// Validates a request; `None` selects [`DEFAULT_WIDTH`].
    ///
    /// # Errors
    ///
    /// Returns [`InvalidWidth`] for widths outside [`MIN_WIDTH`]..=[`MAX_WIDTH`].
    pub fn new(format: ImageFormat, width: Option<u32>) -> Result<Self, InvalidWidth> {
        let width = width.unwrap_or(DEFAULT_WIDTH);
        if !(MIN_WIDTH..=MAX_WIDTH).contains(&width) {
            return Err(InvalidWidth);
        }
        Ok(Self { format, width })
    }
}

/// Why an image could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum MapImageError {
    /// The render queue is full; retrying shortly is expected to succeed.
    #[error("map renderer is busy")]
    Busy,
    #[error("map export storage failed: {0}")]
    Storage(#[from] std::io::Error),
    #[error(transparent)]
    Assets(#[from] AssetError),
    #[error("cannot resample terrain tile {file}: {message}")]
    Resample { file: &'static str, message: String },
    #[error("map canvas cannot be allocated")]
    Canvas,
    #[error("map image encoding failed: {0}")]
    Encode(String),
    #[error("map render task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Clone, Debug)]
struct Encoded {
    file: Arc<File>,
    len: usize,
}

#[derive(Debug)]
pub struct Download {
    encoded: Encoded,
    _slot: tokio::sync::OwnedSemaphorePermit,
}

impl Download {
    pub fn len(&self) -> usize {
        self.encoded.len
    }

    pub fn stream(self) -> impl futures::Stream<Item = std::io::Result<Bytes>> + Send {
        futures::stream::try_unfold((self, 0usize), |(download, offset)| async move {
            if offset == download.len() {
                return Ok(None);
            }
            let len = (download.len() - offset).min(DOWNLOAD_CHUNK);
            let file = download.encoded.file.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                let mut chunk = vec![0; len];
                file.read_exact_at(&mut chunk, offset as u64)?;
                Ok::<_, std::io::Error>(Bytes::from(chunk))
            })
            .await
            .map_err(std::io::Error::other)??;
            Ok(Some((bytes, (download, offset + len))))
        })
    }
}

type ImageKey = (ImageSpec, u64);

/// Renders and caches map images. Cheap to clone; clones share caches and limits.
#[derive(Clone)]
pub struct MapImages {
    shared: Arc<Shared>,
}

struct Shared {
    root: PathBuf,
    /// Deployed source revision and asset contents: with the scene, they decide the bytes.
    revision: String,
    assets: Mutex<Option<Arc<Assets>>>,
    encoded: Mutex<VecDeque<(ImageKey, Encoded)>>,
    render: Arc<Semaphore>,
    queue: Arc<Semaphore>,
}

impl MapImages {
    /// Renderer reading fonts, icons and tiles from a website asset directory.
    ///
    /// Hashes the directory's versioned assets for validators, like the site's `?v=` asset
    /// version; nothing is decoded until the first render, so a missing directory surfaces as
    /// [`MapImageError::Assets`] on requests rather than at startup.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        // Without a known source revision, tags cannot be compared across processes.
        let code = source_commit().unwrap_or_else(|| {
            let started = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            format!("process-{}-{started}", std::process::id())
        });
        let assets = asset_content_version(Path::new(""), &[root.as_path()]).unwrap_or_default();
        Self {
            shared: Arc::new(Shared {
                revision: format!("{code}/{assets}"),
                root,
                assets: Mutex::new(None),
                encoded: Mutex::new(VecDeque::with_capacity(ENCODED_CACHE_ENTRIES + 1)),
                render: Arc::new(Semaphore::new(RENDER_CONCURRENCY)),
                queue: Arc::new(Semaphore::new(RENDER_QUEUE)),
            }),
        }
    }

    /// Strong validator for the image of `scene` in `spec`: equal tags mean byte-identical
    /// bodies, also across deployments, because the digest covers the deployed revision and
    /// asset contents as well as the scene.
    pub fn etag(&self, scene: &MapScene, spec: ImageSpec) -> String {
        let mut hasher = DefaultHasher::new();
        (&self.shared.revision, spec, scene.fingerprint()).hash(&mut hasher);
        format!(
            "\"map-{}-{}-{:016x}\"",
            spec.width,
            spec.format.extension(),
            hasher.finish()
        )
    }

    /// The encoded image of `scene`, rendered unless an identical one is cached.
    ///
    /// # Errors
    ///
    /// [`MapImageError::Busy`] when the render queue is full; otherwise an asset, drawing
    /// or codec failure.
    pub async fn image(&self, scene: MapScene, spec: ImageSpec) -> Result<Download, MapImageError> {
        let slot = Arc::clone(&self.shared.queue)
            .try_acquire_owned()
            .map_err(|_| MapImageError::Busy)?;
        let key = (spec, scene.fingerprint());
        let encoded = self.encoded(scene, key).await?;
        Ok(Download {
            encoded,
            _slot: slot,
        })
    }

    async fn encoded(&self, scene: MapScene, key: ImageKey) -> Result<Encoded, MapImageError> {
        if let Some(bytes) = self.shared.cached(key) {
            return Ok(bytes);
        }
        let permit = Arc::clone(&self.shared.render)
            .acquire_owned()
            .await
            .map_err(|_| MapImageError::Busy)?;
        // Concurrent requests for the same image wait here and reuse the first render.
        if let Some(bytes) = self.shared.cached(key) {
            return Ok(bytes);
        }
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            // The permit lives as long as the work: a disconnected client must not let a
            // second render start while this one is still running.
            let _permit = permit;
            shared.render(&scene, key)
        })
        .await?
    }
}

impl Shared {
    fn render(self: &Arc<Self>, scene: &MapScene, key: ImageKey) -> Result<Encoded, MapImageError> {
        let (spec, _) = key;
        let assets = self.assets()?;
        let frame = Frame::for_width(spec.width);
        let started = Instant::now();
        let mut canvas = terrain::compose(&assets.tiles, frame)?;
        let terrain_done = Instant::now();
        paint::paint(&mut canvas, scene, frame, &assets);
        let paint_done = Instant::now();
        let mut file = tempfile::tempfile()?;
        encode::write(canvas, spec.format, &mut file)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(|_| MapImageError::Canvas)?;
        let bytes = Encoded {
            file: Arc::new(file),
            len,
        };
        tracing::info!(
            width = frame.width(),
            height = frame.height(),
            format = spec.format.extension(),
            bytes = bytes.len,
            terrain_ms = (terrain_done - started).as_millis(),
            paint_ms = (paint_done - terrain_done).as_millis(),
            encode_ms = paint_done.elapsed().as_millis(),
            "rendered map image"
        );
        self.remember(key, bytes.clone());
        Ok(bytes)
    }

    fn assets(&self) -> Result<Arc<Assets>, MapImageError> {
        let mut slot = lock(&self.assets);
        if let Some(assets) = slot.as_ref() {
            return Ok(Arc::clone(assets));
        }
        let assets = Arc::new(Assets::load(&self.root)?);
        *slot = Some(Arc::clone(&assets));
        Ok(assets)
    }

    fn cached(&self, key: ImageKey) -> Option<Encoded> {
        lock(&self.encoded)
            .iter()
            .find(|(cached, _)| *cached == key)
            .map(|(_, bytes)| bytes.clone())
    }

    /// Keeps only the newest image per format and width; older scenes are never served again.
    fn remember(self: &Arc<Self>, key: ImageKey, bytes: Encoded) {
        let mut cache = lock(&self.encoded);
        cache.retain(|((spec, _), _)| *spec != key.0);
        // Serve oversized exports without retaining them: even one entry must fit
        // the cache budget, and its superseded scene must not remain cached.
        if bytes.len > ENCODED_CACHE_BYTES {
            return;
        }
        cache.push_front((key, bytes));
        while cache.len() > ENCODED_CACHE_ENTRIES
            || cache.iter().map(|(_, bytes)| bytes.len).sum::<usize>() > ENCODED_CACHE_BYTES
        {
            cache.pop_back();
        }
        let shared = Arc::downgrade(self);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(shared) = shared.upgrade() {
                lock(&shared.encoded).retain(|(cached, _)| *cached != key);
            }
        });
    }
}

/// Cache state stays consistent even if a render panicked while another thread held a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use sequoia_shared::LiveState;

    use super::*;

    fn file(len: usize) -> Encoded {
        let file = tempfile::tempfile().unwrap();
        file.set_len(len as u64).unwrap();
        Encoded {
            file: Arc::new(file),
            len,
        }
    }

    #[tokio::test]
    async fn stalled_downloads_hold_only_one_chunk_each_and_release_their_slots() {
        use futures::TryStreamExt;
        let images = MapImages::new("/nonexistent-map-assets");
        let spec = ImageSpec::new(ImageFormat::Png, None).unwrap();
        let scene = MapScene::new(&Default::default(), chrono::Utc::now());
        let key = (spec, scene.fingerprint());
        images.shared.remember(key, file(34 * 1024 * 1024));
        let mut clients = Vec::new();
        for _ in 0..RENDER_QUEUE {
            let image = images.image(scene.clone(), spec).await.unwrap();
            let mut stream = Box::pin(image.stream());
            let chunk = stream.try_next().await.unwrap().unwrap();
            assert_eq!(chunk.len(), DOWNLOAD_CHUNK);
            clients.push(stream);
        }
        assert!(matches!(
            images.image(scene.clone(), spec).await,
            Err(MapImageError::Busy)
        ));
        clients.pop();
        assert!(images.image(scene, spec).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn unused_images_expire_after_the_scene_minute() {
        let images = MapImages::new("/nonexistent-map-assets");
        let key = (ImageSpec::new(ImageFormat::Png, None).unwrap(), 1);
        images.shared.remember(key, file(7));
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        assert!(images.shared.cached(key).is_some());
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(images.shared.cached(key).is_none());
    }

    #[tokio::test]
    async fn oversized_exports_are_not_retained_or_replaced_with_a_stale_scene() {
        let images = MapImages::new("/nonexistent-map-assets");
        let spec = ImageSpec::new(ImageFormat::Png, None).expect("default width");
        let other = ImageSpec::new(ImageFormat::Webp, None).expect("default width");
        images.shared.remember((spec, 1), file(11));
        images.shared.remember((other, 1), file(12));

        images
            .shared
            .remember((spec, 2), file(ENCODED_CACHE_BYTES + 1));

        assert!(images.shared.cached((spec, 2)).is_none());
        assert!(images.shared.cached((spec, 1)).is_none());
        assert_eq!(
            images.shared.cached((other, 1)).map(|encoded| encoded.len),
            Some(12)
        );
    }

    #[tokio::test]
    async fn requests_beyond_the_queue_are_turned_away_while_rendering() {
        let map = sequoia_shared::TerritoryMap::from([(
            "Ragni".to_string(),
            scene::tests::territory("Sequoia", "SEQ", chrono::Utc::now()),
        )]);
        let scene = MapScene::new(&map, chrono::Utc::now());
        let spec = ImageSpec::new(ImageFormat::Webp, None).expect("default width");
        let images = MapImages::new("/nonexistent-map-assets");
        let rendering = Arc::clone(&images.shared.render)
            .try_acquire_owned()
            .expect("idle renderer");

        let mut queued: Vec<_> = (0..RENDER_QUEUE)
            .map(|_| Box::pin(images.image(scene.clone(), spec)))
            .collect();
        for request in &mut queued {
            assert!(futures::poll!(request).is_pending());
        }
        let overflow = images.image(scene.clone(), spec).await;

        assert!(matches!(overflow, Err(MapImageError::Busy)));
        drop(queued);
        drop(rendering);
        let after = images.image(scene, spec).await;
        assert!(matches!(after, Err(MapImageError::Assets(_))), "{after:?}");
    }

    #[test]
    fn validators_follow_the_deployed_revision_and_asset_contents() {
        let root =
            std::env::temp_dir().join(format!("sequoia-map-image-revision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fonts")).expect("fonts dir");
        std::fs::write(root.join("fonts/minecraft-bold.otf"), b"font one").expect("font");
        let map = sequoia_shared::TerritoryMap::from([(
            "Ragni".to_string(),
            scene::tests::territory("Sequoia", "SEQ", chrono::Utc::now()),
        )]);
        let scene = MapScene::new(&map, chrono::Utc::now());
        let spec = ImageSpec::new(ImageFormat::Webp, None).expect("default width");
        let tag = || MapImages::new(&root).etag(&scene, spec);

        temp_env::with_var("SOURCE_COMMIT", Some("abc123"), || {
            let deployed = tag();
            // Every process of one deployment agrees, so revalidation survives restarts.
            assert_eq!(tag(), deployed);
            std::fs::write(root.join("fonts/minecraft-bold.otf"), b"font two").expect("font");
            let new_assets = tag();
            assert_ne!(new_assets, deployed);
            let new_code = temp_env::with_var("SOURCE_COMMIT", Some("def456"), tag);
            assert_ne!(new_code, new_assets);
        });
        // An unknown revision never lets two processes share a validator.
        temp_env::with_var_unset("SOURCE_COMMIT", || assert_ne!(tag(), tag()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Writes previews of a saved live state, e.g.
    /// `MAP_IMAGE_PREVIEW_FIXTURE=live-state.json MAP_IMAGE_PREVIEW_DIR=out \
    /// cargo test -p sequoia-server previews -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "writes preview files; set MAP_IMAGE_PREVIEW_FIXTURE and MAP_IMAGE_PREVIEW_DIR"]
    async fn previews() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let fixture = std::env::var("MAP_IMAGE_PREVIEW_FIXTURE").expect("fixture path");
        let out = PathBuf::from(std::env::var("MAP_IMAGE_PREVIEW_DIR").expect("output dir"));
        let live: LiveState =
            serde_json::from_slice(&std::fs::read(fixture).expect("read fixture")).expect("parse");
        let as_of = chrono::DateTime::parse_from_rfc3339(&live.timestamp)
            .expect("timestamp")
            .to_utc();
        let images = MapImages::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../client/public"));
        let widths: Vec<u32> = std::env::var("MAP_IMAGE_PREVIEW_WIDTHS")
            .map(|widths| widths.split(',').filter_map(|w| w.parse().ok()).collect())
            .unwrap_or_else(|_| vec![DEFAULT_WIDTH]);
        for width in widths {
            let formats = match std::env::var("MAP_IMAGE_PREVIEW_FORMATS").as_deref() {
                Ok("png") => vec![ImageFormat::Png],
                Ok("compact") => vec![ImageFormat::CompactPng],
                Ok("webp") => vec![ImageFormat::Webp],
                _ => vec![ImageFormat::Webp, ImageFormat::Png],
            };
            for format in formats {
                let spec = ImageSpec::new(format, Some(width)).expect("width");
                let started = Instant::now();
                let bytes = images
                    .image(MapScene::new(&live.territories, as_of), spec)
                    .await
                    .expect("render");
                let elapsed = started.elapsed();
                let path = out.join(format!("map-{width}.{}", format.extension()));
                let mut out = File::create(&path).unwrap();
                let mut input = &*bytes.encoded.file;
                std::io::Seek::rewind(&mut input).unwrap();
                std::io::copy(&mut input, &mut out).unwrap();
                println!("{} {} bytes in {elapsed:?}", path.display(), bytes.len());
            }
        }
    }
}
