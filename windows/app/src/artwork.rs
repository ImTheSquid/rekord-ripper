//! Bounded asynchronous cover-art thumbnail cache producing `EncodedImage`
//! PNG bytes for WinUI 3 `Image::source_data(...)`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use image::ImageFormat;
use windows_reactor::EncodedImage;

const MAX_CACHE_ENTRIES: usize = 512;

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

    /// Lookup a cached thumbnail, kicking off an asynchronous background decode
    /// on cache miss and invoking `on_ready()` once available.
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
        let path_buf = PathBuf::from(path);
        std::thread::spawn(move || {
            let decoded = decode_thumbnail_png(&path_buf, pixels);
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

fn decode_thumbnail_png(path: &PathBuf, max_px: u32) -> Option<EncodedImage> {
    let img = image::open(path).ok()?;
    let thumb = img.thumbnail(max_px, max_px);
    let mut buf = Cursor::new(Vec::new());
    thumb.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(EncodedImage::new(buf.into_inner()))
}
