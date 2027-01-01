//! Bounded asynchronous cover-art thumbnail cache producing `EncodedImage`
//! PNG bytes for WinUI 3 `Image::source_data(...)`.
//!
//! Supports both local filesystem paths (Rekordbox `share/PIONEER/Artwork/...`)
//! and remote `http://` / `https://` URLs (Bandcamp / SoundCloud cover art
//! previews in the Cover Art Review dialog).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::ImageFormat;
use windows_reactor::EncodedImage;

const MAX_CACHE_ENTRIES: usize = 512;
const MAX_REMOTE_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

pub struct ArtworkCache {
    inner: Mutex<LruMap>,
    in_flight: Mutex<HashSet<(String, u32)>>,
    revision: AtomicU64,
}

struct LruMap {
    entries: HashMap<(String, u32), Option<EncodedImage>>,
    order: VecDeque<(String, u32)>,
}

impl ArtworkCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(LruMap {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
            in_flight: Mutex::new(HashSet::new()),
            revision: AtomicU64::new(0),
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn invalidate_all(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.order.clear();
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    /// True if this `(path_or_url, pixels)` key is currently being fetched/decoded.
    pub fn is_loading(&self, path: &str, pixels: u32) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(path.to_owned(), pixels))
    }

    /// Lookup a cached thumbnail, kicking off an asynchronous background load
    /// (local file decode or HTTPS fetch) on cache miss and invoking `on_ready()`
    /// once available.
    pub fn get_or_load(
        self: &Arc<Self>,
        path: &str,
        pixels: u32,
        on_ready: impl Fn() + Send + 'static,
    ) -> Option<EncodedImage> {
        let key = (path.to_owned(), pixels);
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.entries.get(&key) {
                return hit.clone();
            }
        }
        {
            let mut inflight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(key.clone()) {
                return None;
            }
        }
        let this = Arc::clone(self);
        let target = path.to_owned();
        std::thread::spawn(move || {
            let decoded = if target.starts_with("http://") || target.starts_with("https://") {
                fetch_remote_thumbnail_png(&target, pixels)
            } else {
                decode_local_thumbnail_png(Path::new(&target), pixels)
            };
            {
                let mut guard = this.inner.lock().unwrap_or_else(|e| e.into_inner());
                if guard.entries.len() >= MAX_CACHE_ENTRIES
                    && let Some(old) = guard.order.pop_front()
                {
                    guard.entries.remove(&old);
                }
                guard.order.push_back(key.clone());
                guard.entries.insert(key.clone(), decoded);
            }
            {
                let mut inflight = this.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                inflight.remove(&key);
            }
            this.revision.fetch_add(1, Ordering::AcqRel);
            on_ready();
        });
        None
    }
}

fn encode_thumbnail_png(img: image::DynamicImage, max_px: u32) -> Option<EncodedImage> {
    let thumb = img.thumbnail(max_px, max_px);
    let mut buf = Cursor::new(Vec::new());
    thumb.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(EncodedImage::new(buf.into_inner()))
}

fn decode_local_thumbnail_png(path: &Path, max_px: u32) -> Option<EncodedImage> {
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    encode_thumbnail_png(img, max_px)
}

fn fetch_remote_thumbnail_png(url: &str, max_px: u32) -> Option<EncodedImage> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .build()
        .new_agent();
    let mut resp = agent
        .get(url)
        .header(
            "User-Agent",
            "RekordRipper/2.6 (+https://github.com/Alluja-LLC/rekord-ripper)",
        )
        .call()
        .ok()?;
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(MAX_REMOTE_IMAGE_BYTES)
        .read_to_vec()
        .ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    encode_thumbnail_png(img, max_px)
}
