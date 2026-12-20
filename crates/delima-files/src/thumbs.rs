//! Asynchronous, single-worker thumbnails with a small LRU cache.
//!
//! Modern `gdk-pixbuf` / `glycin` / `librsvg` loaders can abort or race when
//! several worker threads decode at once, so every decode is serialized onto
//! one dedicated worker thread. Only decoded RGBA bytes cross back to the main
//! thread, where they become a `gdk::Texture`. Video thumbnails use
//! `ffmpegthumbnailer` when it is installed. A request never blocks the GTK
//! main loop, and repeated requests for the same path share one job and one
//! cache entry.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::UNIX_EPOCH;

use gtk::gdk;
use gtk::gdk_pixbuf;
use gtk::glib;
use gtk::prelude::*;

use crate::entry::{Entry, Kind};

/// Largest edge a generated thumbnail is decoded to. The view scales it down
/// to the zoom step, so one cached texture serves every icon size.
pub const THUMBNAIL_SIZE: i32 = 256;

/// How many decoded thumbnails stay in memory.
pub const CACHE_CAPACITY: usize = 512;

/// How many decode jobs may run at once.
///
/// Decoding is intentionally serialized: a single dedicated worker thread is
/// the safe concurrency level shared by pixbuf/loader libraries.
pub const MAX_CONCURRENT: usize = 1;

/// Images larger than this are skipped instead of stalling the worker and
/// ballooning memory while decoding an enormous camera scan or RAW-like file.
pub const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Serializes every pixbuf decode, including direct calls from tests or other
/// threads, so no two loader calls can race inside the same process.
static DECODE_LOCK: Mutex<()> = Mutex::new(());

const IMAGE_EXTENSIONS: [&str; 10] = [
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "ico", "tif", "tiff", "svg",
];

const VIDEO_EXTENSIONS: [&str; 14] = [
    "mp4", "mkv", "webm", "avi", "mov", "m4v", "ogv", "flv", "wmv", "mpg", "mpeg", "3gp", "ts",
    "mts",
];

/// Whether an extension belongs to a raster/vector image the pixbuf loader can
/// decode.
#[must_use]
pub fn is_image_extension(extension: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&extension)
}

/// Whether an extension belongs to a video container that
/// `ffmpegthumbnailer` can sample.
#[must_use]
pub fn is_video_extension(extension: &str) -> bool {
    VIDEO_EXTENSIONS.contains(&extension)
}

/// Whether `entry` is worth asking the thumbnail service about.
#[must_use]
pub fn is_thumbnailable(entry: &Entry) -> bool {
    if !matches!(entry.kind, Kind::File | Kind::Symlink) {
        return false;
    }
    is_image_extension(&entry.extension) || is_video_extension(&entry.extension)
}

/// Cache identity for a thumbnail: path, modification time and size.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbKey {
    pub path: PathBuf,
    pub modified_secs: u64,
    pub modified_nanos: u32,
    pub size: u64,
}

/// Builds a thumbnail key from the file's current metadata.
#[must_use]
pub fn key_for(path: &Path) -> Option<ThumbKey> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(key_from_metadata(path, &metadata))
}

fn key_from_metadata(path: &Path, metadata: &std::fs::Metadata) -> ThumbKey {
    let (modified_secs, modified_nanos) = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or((0, 0));
    ThumbKey {
        path: path.to_path_buf(),
        modified_secs,
        modified_nanos,
        size: metadata.len(),
    }
}

/// A tiny insertion-order LRU cache.
///
/// Kept generic and separate from GTK so eviction and recency are tested
/// without a display.
pub struct LruCache<K, V> {
    capacity: usize,
    order: VecDeque<K>,
    map: HashMap<K, V>,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    /// Builds a cache holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    /// Number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Looks a value up and marks it most recently used.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        if !self.map.contains_key(key) {
            return None;
        }
        if let Some(position) = self.order.iter().position(|existing| existing == key)
            && let Some(existing) = self.order.remove(position)
        {
            self.order.push_back(existing);
        }
        self.map.get(key)
    }

    /// Inserts or replaces a value, evicting the least recently used entry
    /// when the cache is at capacity.
    pub fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }
        if self.map.contains_key(&key) {
            if let Some(position) = self.order.iter().position(|existing| existing == &key) {
                self.order.remove(position);
            }
        } else if self.map.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    /// Drops every entry.
    pub fn clear(&mut self) {
        self.order.clear();
        self.map.clear();
    }
}

/// Decoded pixel data handed back from the worker thread.
struct DecodedImage {
    width: i32,
    height: i32,
    rgba: Vec<u8>,
}

/// Decodes a thumbnail synchronously; only the single worker thread (or a test)
/// calls this, and the process-wide lock keeps pixbuf loaders serialized.
fn decode_thumbnail_blocking(path: &Path) -> Option<DecodedImage> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return None;
    }
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if !is_image_extension(&extension) && !is_video_extension(&extension) {
        return None;
    }
    if is_image_extension(&extension) && metadata.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let _guard = DECODE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if is_image_extension(&extension) {
        let pixbuf =
            gdk_pixbuf::Pixbuf::from_file_at_scale(path, THUMBNAIL_SIZE, THUMBNAIL_SIZE, true)
                .ok()?;
        return pixbuf_to_rgba(&pixbuf);
    }
    video_thumbnail_blocking(path)
}

/// Converts a decoded pixbuf to straight RGBA8 bytes on the worker thread.
fn pixbuf_to_rgba(pixbuf: &gdk_pixbuf::Pixbuf) -> Option<DecodedImage> {
    let width = pixbuf.width();
    let height = pixbuf.height();
    let channels = usize::try_from(pixbuf.n_channels()).ok()?;
    let rowstride = usize::try_from(pixbuf.rowstride()).ok()?;
    if width <= 0 || height <= 0 || channels == 0 || channels > 4 {
        return None;
    }
    let width = width as usize;
    let height = height as usize;
    let row_bytes = width.checked_mul(channels)?;
    if rowstride < row_bytes || rowstride.checked_mul(height).is_none() {
        return None;
    }
    let bytes = pixbuf.read_pixel_bytes();
    let data: &[u8] = bytes.as_ref();
    if data.len() < rowstride.checked_mul(height)? {
        return None;
    }
    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    for row in 0..height {
        let start = row * rowstride;
        let pixels = &data[start..start + row_bytes];
        for pixel in pixels.chunks_exact(channels) {
            match channels {
                4 => rgba.extend_from_slice(pixel),
                3 => {
                    rgba.extend_from_slice(pixel);
                    rgba.push(255);
                }
                2 => {
                    rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
                }
                1 => {
                    rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]);
                }
                _ => return None,
            }
        }
    }
    Some(DecodedImage {
        width: width as i32,
        height: height as i32,
        rgba,
    })
}

/// Renders a video frame to PNG with `ffmpegthumbnailer`, then decodes it.
fn video_thumbnail_blocking(path: &Path) -> Option<DecodedImage> {
    let tool = crate::archive::find_program("ffmpegthumbnailer")?;
    let unique = format!(
        "delima-files-thumb-{}-{}.png",
        std::process::id(),
        next_temp_id()
    );
    let output = std::env::temp_dir().join(unique);
    let status = std::process::Command::new(tool)
        .arg("-i")
        .arg(path)
        .arg("-o")
        .arg(&output)
        .arg("-s")
        .arg(THUMBNAIL_SIZE.to_string())
        .arg("-q")
        .arg("8")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    if !status.success() {
        let _ = std::fs::remove_file(&output);
        return None;
    }
    let decoded =
        gdk_pixbuf::Pixbuf::from_file_at_scale(&output, THUMBNAIL_SIZE, THUMBNAIL_SIZE, true)
            .ok()
            .and_then(|pixbuf| pixbuf_to_rgba(&pixbuf));
    let _ = std::fs::remove_file(&output);
    decoded
}

fn next_temp_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn raw_to_texture(image: DecodedImage) -> Option<gdk::Texture> {
    let width = usize::try_from(image.width).ok()?;
    let bytes = glib::Bytes::from_owned(image.rgba);
    let texture = gdk::MemoryTexture::new(
        image.width,
        image.height,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        width.checked_mul(4)?,
    );
    Some(texture.upcast())
}

type ThumbCallback = Box<dyn FnOnce(Option<gdk::Texture>)>;

/// One decode job for the dedicated worker thread.
struct DecodeJob {
    path: PathBuf,
    reply: mpsc::Sender<Option<DecodedImage>>,
    waker: Arc<Mutex<Option<Waker>>>,
}

/// A future resolved by the worker thread after it finishes decoding.
struct DecodeFuture {
    rx: mpsc::Receiver<Option<DecodedImage>>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl Future for DecodeFuture {
    type Output = Option<DecodedImage>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.rx.try_recv() {
            Ok(decoded) => return Poll::Ready(decoded),
            Err(mpsc::TryRecvError::Disconnected) => return Poll::Ready(None),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        {
            let mut slot = this
                .waker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Some(cx.waker().clone());
        }
        // Re-check after publishing the waker: the worker may have sent the
        // result between the first try_recv and storing the waker.
        match this.rx.try_recv() {
            Ok(decoded) => Poll::Ready(decoded),
            Err(mpsc::TryRecvError::Disconnected) => Poll::Ready(None),
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
        }
    }
}

/// The process-wide single decode worker.
fn worker_sender() -> &'static mpsc::Sender<DecodeJob> {
    static WORKER: OnceLock<mpsc::Sender<DecodeJob>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<DecodeJob>();
        let spawned = std::thread::Builder::new()
            .name("delima-files-thumbs".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        decode_thumbnail_blocking(&job.path)
                    }))
                    .ok()
                    .flatten();
                    let _ = job.reply.send(decoded);
                    if let Some(waker) = job
                        .waker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        waker.wake();
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("delima-files: could not start thumbnail worker: {error}");
        }
        tx
    })
}

fn decode_async(path: PathBuf) -> Option<DecodeFuture> {
    let (tx, rx) = mpsc::channel();
    let waker = Arc::new(Mutex::new(None));
    let job = DecodeJob {
        path,
        reply: tx,
        waker: Arc::clone(&waker),
    };
    worker_sender().send(job).ok()?;
    Some(DecodeFuture { rx, waker })
}

struct ServiceState {
    cache: LruCache<ThumbKey, gdk::Texture>,
    waiters: HashMap<ThumbKey, Vec<ThumbCallback>>,
}

/// Shared handle to the thumbnail cache and single-worker queue.
#[derive(Clone)]
pub struct ThumbnailService {
    state: Rc<RefCell<ServiceState>>,
}

impl Default for ThumbnailService {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbnailService {
    /// Builds an empty service.
    pub fn new() -> Self {
        Self {
            state: Rc::new(RefCell::new(ServiceState {
                cache: LruCache::new(CACHE_CAPACITY),
                waiters: HashMap::new(),
            })),
        }
    }

    /// Returns an already-cached texture without starting work.
    pub fn cached(&self, path: &Path) -> Option<gdk::Texture> {
        let key = key_for(path)?;
        let mut state = self.state.borrow_mut();
        state.cache.get(&key).cloned()
    }

    /// Requests a thumbnail for `path`.
    ///
    /// The callback runs on the main thread exactly once with `Some(texture)`
    /// when decoding succeeds or `None` when the file is not decodable. Duplicate
    /// requests share one in-flight job and both callbacks run on completion.
    pub fn request(&self, path: &Path, callback: impl FnOnce(Option<gdk::Texture>) + 'static) {
        let extension = path
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !is_image_extension(&extension) && !is_video_extension(&extension) {
            callback(None);
            return;
        }
        let Some(key) = key_for(path) else {
            callback(None);
            return;
        };
        {
            let mut state = self.state.borrow_mut();
            if let Some(texture) = state.cache.get(&key).cloned() {
                drop(state);
                callback(Some(texture));
                return;
            }
            if let Some(waiters) = state.waiters.get_mut(&key) {
                waiters.push(Box::new(callback));
                return;
            }
            state.waiters.insert(key.clone(), vec![Box::new(callback)]);
        }
        let state = Rc::clone(&self.state);
        let path = path.to_path_buf();
        glib::spawn_future_local(async move {
            let decoded = match decode_async(path) {
                Some(future) => future.await,
                None => None,
            };
            let texture = decoded.and_then(raw_to_texture);
            let (waiters, result) = {
                let mut guard = state.borrow_mut();
                let waiters = guard.waiters.remove(&key).unwrap_or_default();
                if let Some(texture) = texture {
                    guard.cache.insert(key, texture.clone());
                    (waiters, Some(texture))
                } else {
                    (waiters, None)
                }
            };
            for callback in waiters {
                callback(result.clone());
            }
        });
    }

    /// Number of cached thumbnails, for tests and diagnostics.
    #[must_use]
    pub fn cached_count(&self) -> usize {
        self.state.borrow().cache.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_extensions_are_recognised() {
        for extension in [
            "png", "jpg", "jpeg", "webp", "gif", "bmp", "ico", "tiff", "svg",
        ] {
            assert!(is_image_extension(extension), "{extension} is an image");
        }
        assert!(is_video_extension("mp4"));
        assert!(is_video_extension("mkv"));
        assert!(!is_image_extension("txt"));
        assert!(!is_video_extension("zip"));
    }

    #[test]
    fn thumbnailable_entries_skip_directories_and_other_files() {
        let file = |name: &str, extension: &str| {
            let mut entry = Entry::new(
                name.to_string(),
                PathBuf::from("/tmp").join(name),
                Kind::File,
                10,
                0,
                false,
            );
            entry.extension = extension.to_string();
            entry
        };
        assert!(is_thumbnailable(&file("a.png", "png")));
        assert!(is_thumbnailable(&file("clip.mp4", "mp4")));
        assert!(!is_thumbnailable(&file("notes.txt", "txt")));
        let directory = Entry::new(
            "photos.png".into(),
            PathBuf::from("/tmp/photos.png"),
            Kind::Directory,
            0,
            0,
            false,
        );
        assert!(!is_thumbnailable(&directory));
    }

    #[test]
    fn lru_cache_evicts_the_least_recently_used_entry() {
        let mut cache = LruCache::new(2);
        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.len(), 2);
        // Touching "a" makes "b" the eviction victim.
        assert_eq!(cache.get(&"a"), Some(&1));
        cache.insert("c", 3);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"c"), Some(&3));
        // Replacing an existing key keeps its size and refreshes recency.
        cache.insert("a", 10);
        assert_eq!(cache.len(), 2);
        cache.insert("d", 4);
        assert_eq!(cache.get(&"c"), None);
        assert_eq!(cache.get(&"a"), Some(&10));
        assert_eq!(cache.get(&"d"), Some(&4));
    }

    #[test]
    fn zero_capacity_cache_stores_nothing() {
        let mut cache: LruCache<&str, u8> = LruCache::new(0);
        cache.insert("a", 1);
        assert!(cache.is_empty());
        assert_eq!(cache.get(&"a"), None);
    }

    #[test]
    fn decodes_a_png_to_straight_rgba() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-thumb-decode-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let file = scratch.join("red.png");
        const RED_PNG: [u8; 70] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        std::fs::write(&file, RED_PNG).unwrap();
        let decoded = decode_thumbnail_blocking(&file).expect("decode PNG");
        assert!(decoded.width > 0 && decoded.height > 0);
        assert_eq!(decoded.width, THUMBNAIL_SIZE);
        assert_eq!(decoded.height, THUMBNAIL_SIZE);
        assert_eq!(
            decoded.rgba.len(),
            (THUMBNAIL_SIZE * THUMBNAIL_SIZE * 4) as usize
        );
        assert_eq!(&decoded.rgba[..4], &[255, 0, 0, 255]);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn thumbnail_key_tracks_path_size_and_mtime() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-thumb-key-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let file = scratch.join("image.png");
        std::fs::write(&file, b"one").unwrap();
        let first = key_for(&file).expect("key");
        assert_eq!(first.path, file);
        assert_eq!(first.size, 3);
        std::fs::write(&file, b"longer").unwrap();
        let second = key_for(&file).expect("key");
        assert_eq!(second.size, 6);
        assert_ne!(first, second);
        assert!(key_for(&scratch.join("missing.png")).is_none());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn decoding_is_serialized_and_skips_empty_or_huge_files() {
        assert_eq!(MAX_CONCURRENT, 1);
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-thumb-skip-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();

        let empty = scratch.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert!(decode_thumbnail_blocking(&empty).is_none());

        let huge = scratch.join("huge.png");
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        drop(file);
        assert!(decode_thumbnail_blocking(&huge).is_none());

        let garbage = scratch.join("garbage.png");
        std::fs::write(&garbage, b"not an image").unwrap();
        assert!(decode_thumbnail_blocking(&garbage).is_none());
        assert!(decode_thumbnail_blocking(&scratch.join("missing.png")).is_none());
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[gtk::test]
    fn async_requests_share_one_worker_and_deliver_on_the_main_thread() {
        let scratch = std::env::temp_dir().join(format!(
            "delima-files-thumb-async-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        const RED_PNG: [u8; 70] = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        let first = scratch.join("first.png");
        let second = scratch.join("second.png");
        std::fs::write(&first, RED_PNG).unwrap();
        std::fs::write(&second, RED_PNG).unwrap();

        let service = ThumbnailService::new();
        let results = Rc::new(RefCell::new(Vec::new()));
        for path in [first.clone(), first.clone(), second.clone()] {
            let results = Rc::clone(&results);
            service.request(&path, move |texture| {
                results.borrow_mut().push(texture.is_some());
            });
        }
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while results.borrow().len() < 3 && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(&*results.borrow(), &[true, true, true]);
        assert_eq!(service.cached_count(), 2);
        assert!(service.cached(&first).is_some());
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
