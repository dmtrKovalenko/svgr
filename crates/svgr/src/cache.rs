#![allow(missing_docs)]
use lru::LruCache;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::hash::{BuildHasher, Hash, Hasher};
use tiny_skia::{IntSize, Pixmap, BYTES_PER_PIXEL};
use usvgr::{
    ahash::{self, AHashMap},
    lru,
};

/// Default maximum memory for static cache (64 MB)
const DEFAULT_STATIC_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

const DEFAULT_STATIC_CACHE_INITIAL_CAPACITY: usize = 256;

/// Default maximum memory for the LRU cache (256 MB)
const DEFAULT_LRU_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Default maximum memory a [`PixmapPool`] keeps for reuse (64 MB)
const DEFAULT_POOL_MAX_IDLE_BYTES: usize = 64 * 1024 * 1024;

/// A pixmap and the size of its allocation, which can be larger than the pixmap when the
/// buffer comes from a [`PixmapPool`].
#[derive(Debug)]
struct PooledPixmap {
    pixmap: Pixmap,
    capacity: usize,
}

impl PooledPixmap {
    fn new(pixmap: Pixmap) -> Self {
        let size =
            IntSize::from_wh(pixmap.width(), pixmap.height()).expect("a pixmap is never empty");
        let data = pixmap.take();
        let capacity = data.capacity();
        Self {
            pixmap: Pixmap::from_vec(data, size).expect("the data of a pixmap matches its size"),
            capacity,
        }
    }
}

#[derive(Debug)]
struct LruCacheInternal<HashBuilder: BuildHasher = ahash::RandomState> {
    lru: LruCache<u64, PooledPixmap>,
    hash_builder: HashBuilder,
    /// Remember only the key of a large layer until it has been drawn twice.
    recent: LruCache<u64, ()>,
    /// Memory allocated for the pixmaps in `lru`.
    bytes: usize,
    max_bytes: usize,
}

impl<HashBuilder: BuildHasher> LruCacheInternal<HashBuilder> {
    fn new(lru_size: usize, hash_builder: HashBuilder) -> Option<Self> {
        Some(Self {
            lru: LruCache::new(std::num::NonZeroUsize::new(lru_size)?),
            hash_builder,
            // Enough for all layers of a frame that the cache can hold.
            recent: LruCache::new(std::num::NonZeroUsize::new(lru_size.max(64))?),
            bytes: 0,
            max_bytes: DEFAULT_LRU_CACHE_MAX_BYTES,
        })
    }

    /// Stores the pixmap as the most recently used entry and gives the entries that no
    /// longer fit into the capacity or the memory budget back to the pool.
    fn insert(&mut self, hash: u64, pixmap: PooledPixmap, pixmap_pool: &PixmapPool) {
        self.bytes += pixmap.capacity;
        if let Some((_, evicted)) = self.lru.push(hash, pixmap) {
            self.bytes -= evicted.capacity;
            pixmap_pool.release_pooled(evicted);
        }

        while self.bytes > self.max_bytes && self.lru.len() > 1 {
            let Some((_, evicted)) = self.lru.pop_lru() else {
                break;
            };
            self.bytes -= evicted.capacity;
            pixmap_pool.release_pooled(evicted);
        }
    }
}

/// Statistics for cache performance monitoring.
///
/// Only available when the `cache-stats` feature is enabled.
#[cfg(feature = "cache-stats")]
#[derive(Debug, Clone, Copy, Default)]
pub struct CacheStats {
    /// Number of cache hits (element found in cache)
    pub hits: u64,
    /// Number of cache misses (element not found, had to render)
    pub misses: u64,
    /// Number of elements inserted into cache
    pub inserts: u64,
    /// Number of elements evicted from cache (memory limit reached)
    pub evictions: u64,
    /// Total bytes currently used by cached pixmaps
    pub bytes_used: usize,
}

#[cfg(feature = "cache-stats")]
impl CacheStats {
    /// Returns the cache hit rate as a percentage (0.0 - 1.0)
    #[inline]
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

#[cfg(feature = "cache-stats")]
impl std::fmt::Display for CacheStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CacheStats {{ hits: {}, misses: {}, inserts: {}, evictions: {}, bytes_used: {}, hit_rate: {:.2}% }}",
            self.hits,
            self.misses,
            self.inserts,
            self.evictions,
            self.bytes_used,
            self.hit_rate() * 100.0,
        )
    }
}

/// The number of keys the static cache remembers to tell content that is drawn again
/// from content that changes on every frame.
const STATIC_CACHE_RECENT_KEYS: usize = 1024;

#[derive(Debug)]
struct StaticEntry {
    pixmap: Pixmap,
    /// The last render that used the entry.
    last_used: u64,
}

#[derive(Debug)]
struct StaticCache {
    entries: AHashMap<u64, StaticEntry>,
    /// The static hashes and the keys that were drawn recently.
    recent: LruCache<u64, ()>,
    bytes_used: usize,
    max_bytes: usize,
    /// Counts the calls of [`crate::render`].
    render: u64,
    #[cfg(feature = "cache-stats")]
    stats: CacheStats,
}

impl StaticCache {
    fn new() -> Self {
        Self::with_config(
            DEFAULT_STATIC_CACHE_MAX_BYTES,
            DEFAULT_STATIC_CACHE_INITIAL_CAPACITY,
        )
    }

    fn with_config(max_bytes: usize, initial_capacity: usize) -> Self {
        Self {
            entries: AHashMap::with_capacity(initial_capacity),
            recent: LruCache::new(STATIC_CACHE_RECENT_KEYS.try_into().unwrap()),
            bytes_used: 0,
            max_bytes,
            render: 0,
            #[cfg(feature = "cache-stats")]
            stats: CacheStats::default(),
        }
    }

    /// Unlimited cache with no memory bounds
    fn unlimited() -> Self {
        Self::with_config(0, DEFAULT_STATIC_CACHE_INITIAL_CAPACITY)
    }

    fn get(&mut self, key: u64) -> Option<&Pixmap> {
        let entry = self.entries.get_mut(&key);
        #[cfg(feature = "cache-stats")]
        if entry.is_some() {
            self.stats.hits += 1;
        } else {
            self.stats.misses += 1;
        }
        let entry = entry?;
        entry.last_used = self.render;
        Some(&entry.pixmap)
    }

    /// Whether to keep the pixels of `key`, which was not in the cache.
    ///
    /// The first content of a `static_hash` is kept at once. Other content of it, as in a
    /// parent with an animated `fill`, has to be drawn twice: it can be new on every frame.
    fn admits(&mut self, static_hash: u64, key: u64, size: IntSize) -> bool {
        let is_new = self.recent.put(static_hash, ()).is_none();
        let is_repeated = self.recent.put(key, ()).is_some();
        (is_new || is_repeated)
            && PixmapPool::data_len_for_size(size).is_some_and(|len| self.make_room(len))
    }

    /// Frees entries that neither this nor the previous render used until `len` bytes fit.
    /// The ones in use stay: replacing them would redraw all of them on every frame.
    fn make_room(&mut self, len: usize) -> bool {
        let fits = |used: usize| self.max_bytes == 0 || used + len <= self.max_bytes;
        if fits(self.bytes_used) {
            return true;
        }

        let mut unused: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.last_used + 1 < self.render)
            .map(|(key, entry)| (entry.last_used, *key, entry.pixmap.data().len()))
            .collect();
        if !fits(self.bytes_used - unused.iter().map(|(_, _, len)| len).sum::<usize>()) {
            return false;
        }

        unused.sort_unstable();
        for (_, key, freed) in unused {
            if self.max_bytes >= self.bytes_used + len {
                break;
            }
            self.entries.remove(&key);
            self.bytes_used -= freed;
            #[cfg(feature = "cache-stats")]
            {
                self.stats.evictions += 1;
            }
        }
        true
    }

    fn insert(&mut self, key: u64, pixmap: Pixmap) -> bool {
        let len = pixmap.data().len();
        if let Some(old) = self.entries.remove(&key) {
            self.bytes_used -= old.pixmap.data().len();
        }
        if !self.make_room(len) {
            return false;
        }

        self.bytes_used += len;
        self.entries.insert(
            key,
            StaticEntry {
                pixmap,
                last_used: self.render,
            },
        );
        #[cfg(feature = "cache-stats")]
        {
            self.stats.inserts += 1;
            self.stats.bytes_used = self.bytes_used;
        }
        true
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.recent.clear();
        self.bytes_used = 0;
        #[cfg(feature = "cache-stats")]
        {
            self.stats = CacheStats::default();
        }
    }
}

/// Configuration options for the static cache
#[derive(Debug, Clone)]
pub struct StaticCacheConfig {
    /// Maximum memory in bytes for the static cache (0 = unlimited)
    pub max_bytes: usize,
    /// Initial capacity for the HashMap (reduces rehashing for large SVGs)
    pub initial_capacity: usize,
}

impl Default for StaticCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_STATIC_CACHE_MAX_BYTES,
            initial_capacity: DEFAULT_STATIC_CACHE_INITIAL_CAPACITY,
        }
    }
}

impl StaticCacheConfig {
    /// Create config for unlimited memory usage
    pub fn unlimited() -> Self {
        Self {
            max_bytes: 0,
            initial_capacity: DEFAULT_STATIC_CACHE_INITIAL_CAPACITY,
        }
    }

    /// Create config optimized for large SVGs with many repeating elements
    pub fn for_large_repeating_svgs() -> Self {
        Self {
            max_bytes: 256 * 1024 * 1024, // 256 MB
            initial_capacity: 1024,       // Larger initial capacity
        }
    }

    /// Create config with specific memory limit in megabytes
    pub fn with_max_mb(mb: usize) -> Self {
        Self {
            max_bytes: mb * 1024 * 1024,
            initial_capacity: DEFAULT_STATIC_CACHE_INITIAL_CAPACITY,
        }
    }
}

/// Defines rendering cache with both LRU cache for dynamic elements and
/// persistent cache for static elements.
///
/// The cache has two tiers:
/// 1. **Static cache**: For elements with compile-time known content (identified by `static_hash`).
///    These are rendered once at their bounding box and cached permanently using the hash directly.
///    Includes a bloom filter for fast negative lookups and memory bounds to prevent unbounded growth.
/// 2. **LRU cache**: For dynamic elements that may change between frames.
///    Uses least-recently-used eviction when the capacity or the memory budget
///    ([`SvgrCache::with_lru_max_bytes`], 256 MB by default) is reached.
///
/// ## Optimizations for Large Repeating SVGs
///
/// The static cache is optimized for SVGs with many identical elements:
/// - **Bloom filter**: Provides O(1) negative lookups, avoiding HashMap access for uncached elements
/// - **Memory bounds**: Configurable max memory prevents unbounded cache growth
/// - **Pre-sized HashMap**: Reduces rehashing overhead for large element counts
/// - **Statistics tracking**: Enables monitoring cache efficiency
///
/// Pass `&mut SvgrCache::none()` if you don't need any caching.
#[derive(Debug)]
pub struct SvgrCache<RandomState: BuildHasher = ahash::RandomState> {
    /// LRU cache for dynamic elements
    lru_cache: Option<LruCacheInternal<RandomState>>,
    /// Persistent cache for static elements (compile-time known content)
    static_cache: Option<StaticCache>,
    /// Raster images already resampled to the size they are drawn at
    pub(crate) images: Option<ImageResampleCache>,
    /// Rendered layers of filtered groups keyed by their content, see `render_isolated_group`
    pub(crate) layers: Option<LayerCache>,
}

/// Least recently used layers within a memory budget.
#[derive(Debug)]
pub(crate) struct LayerCache {
    lru: LruCache<u64, CachedLayer>,
    bytes: usize,
}

impl LayerCache {
    const MAX_BYTES: usize = 64 * 1024 * 1024;

    fn new() -> Self {
        Self {
            lru: LruCache::unbounded(),
            bytes: 0,
        }
    }

    pub(crate) fn get(&mut self, key: u64) -> Option<&CachedLayer> {
        self.lru.get(&key)
    }

    /// Whether a layer is small enough to be kept.
    pub(crate) fn admits(size: IntSize) -> bool {
        PixmapPool::data_len_for_size(size).is_some_and(|len| len <= Self::MAX_BYTES / 8)
    }

    /// The buffer of a layer can come from the pool, which rounds the size up.
    fn memory(layer: &CachedLayer) -> usize {
        PixmapPool::allocation_len(layer.pixmap.data().len())
    }

    pub(crate) fn insert(&mut self, key: u64, layer: CachedLayer) {
        self.bytes += Self::memory(&layer);
        if let Some(replaced) = self.lru.put(key, layer) {
            self.bytes -= Self::memory(&replaced);
        }
        while self.bytes > Self::MAX_BYTES {
            let Some((_, evicted)) = self.lru.pop_lru() else {
                break;
            };
            self.bytes -= Self::memory(&evicted);
        }
    }
}

/// A rendered group layer and where it was drawn, so the same content drawn at another
/// position can be shifted instead of rendered again.
#[derive(Debug)]
pub(crate) struct CachedLayer {
    pub(crate) pixmap: Pixmap,
    /// Canvas position of the pixmap's top left corner.
    pub(crate) origin: (i32, i32),
    /// Translation of the transform the layer was rendered with.
    pub(crate) translation: (f32, f32),
}

/// Raster images resampled to their on-canvas size and sub-pixel position. Resampling
/// (bicubic in floating point) is by far the most expensive part of drawing an image, and
/// most images are drawn at the same size frame after frame, only their whole pixel
/// position may change.
#[derive(Debug)]
pub(crate) struct ImageResampleCache {
    entries: LruCache<u64, (ImageSource, Pixmap)>,
    /// Keys drawn recently. An image is only resampled into the cache when it shows up
    /// again, so images drawn once (every video frame) never pay for caching.
    seen: VecDeque<u64>,
    /// Number of draws before a resampled copy was available.
    first_draws: u64,
    /// Images averaged down by a power of two, the source of images drawn below half
    /// size. Unlike `entries` they do not depend on the size and position the image is
    /// drawn at, so an image that changes its size every frame is not reduced every frame.
    reduced: LruCache<u64, (ImageSource, ReducedImage)>,
    reduced_bytes: usize,
    /// Keys of images reduced recently. Like `seen`: a reduced image is kept when it is
    /// needed again. It holds more keys than a frame has images, or none would be kept.
    reduced_seen: LruCache<u64, ()>,
}

/// The image an entry was made from. A key holds the address of its image, and a new
/// image can get the address and the id of a freed one. The weak reference keeps the
/// allocation, so while the entry lives no other image has its address.
type ImageSource = std::sync::Weak<usvgr::PreloadedImageData>;

fn is_source(source: &ImageSource, img: &std::sync::Arc<usvgr::PreloadedImageData>) -> bool {
    std::ptr::eq(source.as_ptr(), std::sync::Arc::as_ptr(img))
}

/// A reduced image and the number of times it was halved.
pub(crate) type ReducedImage = std::sync::Arc<(Pixmap, u32)>;

impl Default for ImageResampleCache {
    fn default() -> Self {
        Self {
            entries: LruCache::new(std::num::NonZeroUsize::new(8).unwrap()),
            seen: VecDeque::with_capacity(16),
            first_draws: 0,
            reduced: LruCache::unbounded(),
            reduced_bytes: 0,
            reduced_seen: LruCache::new(std::num::NonZeroUsize::new(4096).unwrap()),
        }
    }
}

impl ImageResampleCache {
    /// The resampled copy of `img` for `key`.
    pub(crate) fn get(
        &mut self,
        key: u64,
        img: &std::sync::Arc<usvgr::PreloadedImageData>,
    ) -> Option<&Pixmap> {
        let (source, pixmap) = self.entries.get(&key)?;
        is_source(source, img).then_some(pixmap)
    }

    /// Returns true when `key` was seen recently, remembers it otherwise.
    pub(crate) fn seen_before(&mut self, key: u64) -> bool {
        if self.seen.contains(&key) {
            return true;
        }
        if self.seen.len() == self.seen.capacity() {
            self.seen.pop_front();
        }
        self.seen.push_back(key);
        self.first_draws = self.first_draws.wrapping_add(1);
        false
    }

    pub(crate) fn insert(
        &mut self,
        key: u64,
        img: &std::sync::Arc<usvgr::PreloadedImageData>,
        pixmap: Pixmap,
    ) -> &Pixmap {
        self.entries
            .put(key, (std::sync::Arc::downgrade(img), pixmap));
        &self.entries.peek(&key).unwrap().1
    }

    /// Reduced images kept per cache. A reduced image is at most a quarter of its source.
    pub(crate) const MAX_REDUCED_BYTES: usize = 32 * 1024 * 1024;

    /// The reduced copy of `img` for `key`.
    pub(crate) fn reduced(
        &mut self,
        key: u64,
        img: &std::sync::Arc<usvgr::PreloadedImageData>,
    ) -> Option<ReducedImage> {
        let (source, reduced) = self.reduced.get(&key)?;
        is_source(source, img).then(|| reduced.clone())
    }

    /// Returns true when the image of `key` was reduced recently, remembers it otherwise.
    pub(crate) fn reduced_before(&mut self, key: u64) -> bool {
        self.reduced_seen.put(key, ()).is_some()
    }

    pub(crate) fn insert_reduced(
        &mut self,
        key: u64,
        img: &std::sync::Arc<usvgr::PreloadedImageData>,
        image: ReducedImage,
    ) {
        let size = image.0.data().len();
        if size > Self::MAX_REDUCED_BYTES {
            return;
        }

        self.reduced_bytes += size;
        let entry = (std::sync::Arc::downgrade(img), image);
        if let Some((_, replaced)) = self.reduced.put(key, entry) {
            self.reduced_bytes -= replaced.0.data().len();
        }
        while self.reduced_bytes > Self::MAX_REDUCED_BYTES {
            let Some((_, (_, evicted))) = self.reduced.pop_lru() else {
                break;
            };
            self.reduced_bytes -= evicted.0.data().len();
        }
    }
}

impl SvgrCache {
    /// Creates a new cache with the specified LRU capacity.
    /// Static caching is enabled by default with a 64MB memory limit.
    ///
    /// If capacity <= 0 then the LRU cache is disabled but static cache remains active.
    /// Uses `ahash` as a hasher, if you want to specify custom hasher use `new_with_hasher` fn.
    pub fn new(lru_size: usize) -> Self {
        Self::new_sized(lru_size)
    }

    /// Creates a new cache with static caching only (no LRU cache).
    ///
    /// This is useful when you only want to cache compile-time static elements
    /// and don't need caching for dynamic elements.
    pub fn static_only() -> Self {
        Self {
            lru_cache: None,
            static_cache: Some(StaticCache::new()),
            images: Some(ImageResampleCache::default()),
            layers: None,
        }
    }

    /// Creates a new cache optimized for large SVGs with many repeating elements.
    ///
    /// This configuration:
    /// - Uses a larger initial HashMap capacity to reduce rehashing
    /// - Has a higher memory limit (256MB) for more cache entries
    /// - Includes bloom filter for fast negative lookups
    pub fn for_large_repeating_svgs(lru_size: usize) -> Self {
        let config = StaticCacheConfig::for_large_repeating_svgs();
        Self::with_static_config(lru_size, config)
    }

    /// Creates a new cache with custom static cache configuration.
    pub fn with_static_config(lru_size: usize, config: StaticCacheConfig) -> Self {
        let lru_cache = LruCacheInternal::new(lru_size, ahash::RandomState::default());

        Self {
            lru_cache,
            static_cache: Some(StaticCache::with_config(
                config.max_bytes,
                config.initial_capacity,
            )),
            images: Some(ImageResampleCache::default()),
            layers: (lru_size > 0).then(LayerCache::new),
        }
    }
}

/// The pool never keeps more buffers than this, so looking for a fitting one stays cheap.
const POOL_MAX_IDLE_PIXMAPS: usize = 64;

#[derive(Debug)]
struct IdlePixmaps {
    /// Oldest first.
    pixmaps: VecDeque<PooledPixmap>,
    bytes: usize,
    max_bytes: usize,
}

/// Recycles idle buffers for layers whose dimensions change between frames.
/// New buffers have up to 12.5% spare space (one page for small layers).
/// A shrinking layer can reuse a buffer up to twice its size or one page larger.
///
/// The pool keeps at most [`PixmapPool::with_max_idle_bytes`] of memory (64 MB by default)
/// and frees the buffers that were given back the longest ago first.
#[derive(Debug)]
pub struct PixmapPool {
    /// `release` returns a reference into this queue without a runtime check. The reference
    /// is valid until the pool is used again: the next `take_or_allocate` can hand the
    /// buffer out and the next `release` can free it.
    idle: UnsafeCell<IdlePixmaps>,
}

impl PixmapPool {
    /// Creates a new pixmap pool without any preallocated pixmaps.
    pub fn new() -> Self {
        Self::with_max_idle_bytes(DEFAULT_POOL_MAX_IDLE_BYTES)
    }

    /// Creates a new pixmap pool that can keep `capacity` pixmaps without growing its queue.
    pub fn new_with_capacity(capacity: usize) -> Self {
        let pool = Self::new();
        unsafe {
            (*pool.idle.get())
                .pixmaps
                .reserve(capacity.min(POOL_MAX_IDLE_PIXMAPS));
        }
        pool
    }

    /// Creates a new pixmap pool that keeps at most `max_bytes` of unused buffers for reuse.
    /// The buffer that was given back last is always kept.
    pub fn with_max_idle_bytes(max_bytes: usize) -> Self {
        Self {
            idle: UnsafeCell::new(IdlePixmaps {
                pixmaps: VecDeque::new(),
                bytes: 0,
                max_bytes,
            }),
        }
    }

    /// Memory of the buffers that wait for reuse.
    pub fn idle_bytes(&self) -> usize {
        unsafe { (*self.idle.get()).bytes }
    }

    fn data_len_for_size(size: IntSize) -> Option<usize> {
        let length = size.width().checked_mul(size.height())? as usize;

        length.checked_mul(BYTES_PER_PIXEL)
    }

    /// The size of a new buffer for `len` bytes: `len` rounded up to a multiple of a
    /// sixteenth of the next power of two, which adds at most 12.5%. Below 64 KB it is
    /// rounded up to a page.
    fn allocation_len(len: usize) -> usize {
        let step = len
            .checked_next_power_of_two()
            .map_or(1, |power| (power / 16).max(4096));

        len.checked_next_multiple_of(step).unwrap_or(len)
    }

    /// Take the smallest fitting buffer up to twice the size or one extra page.
    fn take_idle(&self, len: usize) -> Option<Vec<u8>> {
        let idle = unsafe { &mut *self.idle.get() };
        let max_capacity = len.saturating_add(len.max(4096));

        let (index, _) = idle
            .pixmaps
            .iter()
            .enumerate()
            .filter(|(_, idle)| idle.capacity >= len && idle.capacity <= max_capacity)
            .min_by_key(|(_, idle)| idle.capacity)?;

        let pixmap = idle.pixmaps.remove(index)?;
        idle.bytes -= pixmap.capacity;
        Some(pixmap.pixmap.take())
    }

    pub(crate) fn take_or_allocate(&self, width: u32, height: u32) -> Option<Pixmap> {
        let size = IntSize::from_wh(width, height)?;
        let len = Self::data_len_for_size(size)?;

        let buffer = match self.take_idle(len) {
            Some(mut buffer) => {
                // Keep the allocation and initialize exactly the active pixels.
                buffer.clear();
                buffer.resize(len, 0);
                buffer
            }
            None => {
                // Zeroed by the allocator, pages that are never drawn to stay untouched.
                let mut buffer = vec![0; Self::allocation_len(len)];
                buffer.truncate(len);
                buffer
            }
        };

        Pixmap::from_vec(buffer, size)
    }

    /// Gives a pixmap back for reuse. The returned reference is valid until the pool is
    /// used again.
    pub(crate) fn release<'a>(&'a self, pixmap: Pixmap) -> &'a Pixmap {
        self.release_pooled(PooledPixmap::new(pixmap))
    }

    fn release_pooled(&self, pixmap: PooledPixmap) -> &Pixmap {
        let idle = unsafe { &mut *self.idle.get() };
        idle.bytes += pixmap.capacity;
        idle.pixmaps.push_back(pixmap);

        // The pixmap that was just released stays, the caller may still read it.
        while idle.pixmaps.len() > 1
            && (idle.bytes > idle.max_bytes || idle.pixmaps.len() > POOL_MAX_IDLE_PIXMAPS)
        {
            let Some(freed) = idle.pixmaps.pop_front() else {
                break;
            };
            idle.bytes -= freed.capacity;
        }

        // Safe because we just pushed the pixmap and the pool is guaranteed to live longer
        &idle
            .pixmaps
            .back()
            .expect("Failed to get back stored pixmap")
            .pixmap
    }
}

impl Default for PixmapPool {
    fn default() -> Self {
        Self::new()
    }
}

impl<THashBuilder: BuildHasher + Default> SvgrCache<THashBuilder> {
    /// Creates a no cache value. Neither LRU nor static caching is enabled.
    pub fn none() -> Self {
        Self {
            lru_cache: None,
            static_cache: None,
            images: None,
            layers: None,
        }
    }

    /// Creates a new cache with the specified LRU capacity and static caching enabled.
    /// If capacity <= 0 then only static caching is used.
    pub fn new_sized(lru_size: usize) -> Self {
        let lru_cache = LruCacheInternal::new(lru_size, THashBuilder::default());

        Self {
            lru_cache,
            static_cache: Some(StaticCache::new()),
            images: Some(ImageResampleCache::default()),
            layers: (lru_size > 0).then(LayerCache::new),
        }
    }

    /// Creates a new cache with only LRU caching (no static cache).
    /// Use this if you don't want permanent caching of static elements.
    pub fn lru_only(lru_size: usize) -> Self {
        if lru_size > 0 {
            Self {
                lru_cache: LruCacheInternal::new(lru_size, THashBuilder::default()),
                static_cache: None,
                images: Some(ImageResampleCache::default()),
                layers: (lru_size > 0).then(LayerCache::new),
            }
        } else {
            Self::none()
        }
    }

    /// Creates a new cache with unlimited static cache memory.
    /// Use with caution - cache can grow unbounded for large SVGs.
    pub fn unlimited_static(lru_size: usize) -> Self {
        let lru_cache = LruCacheInternal::new(lru_size, THashBuilder::default());

        Self {
            lru_cache,
            static_cache: Some(StaticCache::unlimited()),
            images: Some(ImageResampleCache::default()),
            layers: (lru_size > 0).then(LayerCache::new),
        }
    }

    /// Returns the number of entries in the static cache.
    pub fn static_cache_len(&self) -> usize {
        self.static_cache.as_ref().map_or(0, |c| c.entries.len())
    }

    /// Returns the total bytes used by the static cache.
    pub fn static_cache_bytes(&self) -> usize {
        self.static_cache.as_ref().map_or(0, |c| c.bytes_used)
    }

    /// Returns cache statistics for performance monitoring.
    ///
    /// Only available when the `cache-stats` feature is enabled.
    #[cfg(feature = "cache-stats")]
    pub fn static_cache_stats(&self) -> CacheStats {
        self.static_cache
            .as_ref()
            .map_or(CacheStats::default(), |c| c.stats)
    }

    /// Prints a summary of static cache statistics to stdout.
    ///
    /// This is a convenience method for calling libraries to inspect cache
    /// performance. Only available when the `cache-stats` feature is enabled.
    /// When the feature is disabled this method is a no-op.
    #[cfg(feature = "cache-stats")]
    pub fn print_stats(&self) {
        let stats = self.static_cache_stats();
        println!(
            "[svgr] static cache: entries={}, bytes={}, hits={}, misses={}, inserts={}, evictions={}, hit_rate={:.2}%",
            self.static_cache_len(),
            stats.bytes_used,
            stats.hits,
            stats.misses,
            stats.inserts,
            stats.evictions,
            stats.hit_rate() * 100.0,
        );
    }

    /// No-op when the `cache-stats` feature is disabled.
    #[cfg(not(feature = "cache-stats"))]
    pub fn print_stats(&self) {}

    /// Clears the static cache, freeing all cached pixmaps.
    pub fn clear_static_cache(&mut self) {
        if let Some(cache) = &mut self.static_cache {
            cache.clear();
        }
    }

    /// Returns true if static caching is enabled.
    pub fn has_static_cache(&self) -> bool {
        self.static_cache.is_some()
    }

    /// Starts a new render. Static layers that the last two renders did not use can be freed.
    pub(crate) fn begin_render(&mut self) {
        if let Some(cache) = &mut self.static_cache {
            cache.render += 1;
        }
    }

    /// The pixels stored with [`Self::insert_static`].
    #[inline]
    pub(crate) fn get_static(&mut self, key: u64) -> Option<&Pixmap> {
        self.static_cache.as_mut()?.get(key)
    }

    /// Whether to draw the content of `key` into a layer of its own for the static cache.
    pub(crate) fn admits_static(&mut self, static_hash: u64, key: u64, size: IntSize) -> bool {
        self.static_cache
            .as_mut()
            .is_some_and(|cache| cache.admits(static_hash, key, size))
    }

    /// `key` has to cover everything the pixels depend on. A `static_hash` does not: it
    /// identifies the source of a node, and the node also inherits from its parents.
    #[inline]
    pub(crate) fn insert_static(&mut self, key: u64, pixmap: Pixmap) {
        if let Some(cache) = &mut self.static_cache {
            cache.insert(key, pixmap);
        }
    }

    /// Limits the memory of the LRU cache. The least recently used pixmaps are dropped
    /// when the pixmaps in the cache take more than `max_bytes`, whatever the capacity is.
    /// A pixmap larger than the limit is not cached at all. Pixmaps that are in the cache
    /// already and do not fit into the new limit are freed.
    pub fn with_lru_max_bytes(mut self, max_bytes: usize) -> Self {
        if let Some(cache) = self.lru_cache.as_mut() {
            cache.max_bytes = max_bytes;
            while cache.bytes > max_bytes {
                let Some((_, evicted)) = cache.lru.pop_lru() else {
                    break;
                };
                cache.bytes -= evicted.capacity;
            }
        }
        self
    }

    /// Returns the memory allocated for the pixmaps in the LRU cache.
    pub fn lru_cache_bytes(&self) -> usize {
        self.lru_cache.as_ref().map_or(0, |cache| cache.bytes)
    }

    fn hash(
        &self,
        size: IntSize,
        transform: tiny_skia::Transform,
        node: &impl Hash,
    ) -> Option<u64> {
        use usvgr::hashers::CustomHash;
        let cache = self.lru_cache.as_ref()?;

        let mut hasher = cache.hash_builder.build_hasher();
        node.hash(&mut hasher);
        size.width().hash(&mut hasher);
        size.height().hash(&mut hasher);
        transform.custom_hash(&mut hasher);
        Some(Hasher::finish(&hasher))
    }

    /// Avoid allocating a screen-sized layer for an animated gradient.
    pub(crate) fn repeated_gradient(
        &mut self,
        size: IntSize,
        transform: tiny_skia::Transform,
        gradient: &impl Hash,
    ) -> bool {
        let Some(key) = self.hash(size, transform, gradient) else {
            return false;
        };
        let lru = self.lru_cache.as_mut().unwrap();
        let fits = PixmapPool::data_len_for_size(size)
            .is_some_and(|len| PixmapPool::allocation_len(len) <= lru.max_bytes);
        fits && (lru.lru.contains(&key) || lru.recent.put(key, ()).is_some())
    }

    /// Draws `node` with `f` or returns the pixmap it was drawn to before.
    ///
    /// Uncached pixmaps belong to `pixmap_pool`. Draw from them before the pool
    /// is used again, see [`PixmapPool::release`].
    pub(crate) fn with_subpixmap_cache<'a, F: FnOnce(Pixmap, &mut Self) -> Option<Pixmap>>(
        &'a mut self,
        node: &impl Hash,
        transform: tiny_skia::Transform,
        pixmap_pool: &'a PixmapPool,
        size: IntSize,
        f: F,
    ) -> Option<&'a Pixmap> {
        let Some(hash) = self.hash(size, transform, node) else {
            let pixmap = pixmap_pool.take_or_allocate(size.width(), size.height())?;
            return Some(pixmap_pool.release(f(pixmap, self)?));
        };

        // `get` marks the entry as used, so pixmaps that are drawn on every frame outlive
        // the ones that were drawn once.
        if self.lru_cache.as_mut()?.lru.get(&hash).is_none() {
            let pixmap = pixmap_pool.take_or_allocate(size.width(), size.height())?;
            let before = self.images.as_ref().map(|images| images.first_draws);
            let pixmap = PooledPixmap::new(f(pixmap, self)?);

            // Animated layers with new keys every frame can reuse the same buffer
            // without evicting layers that will be drawn again. Keep the first
            // image draw: sampling into a separate buffer later can round differently.
            let sampled = before != self.images.as_ref().map(|images| images.first_draws);
            let cache = self.lru_cache.as_mut()?;
            if pixmap.capacity > cache.max_bytes
                || (!sampled
                    && pixmap.capacity >= 64 * 1024
                    && cache.recent.put(hash, ()).is_none())
            {
                return Some(pixmap_pool.release_pooled(pixmap));
            }
            cache.insert(hash, pixmap, pixmap_pool);
        }

        let cached = self.lru_cache.as_ref()?.lru.peek(&hash)?;
        Some(&cached.pixmap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: usize = 1024 * 1024;

    fn cached<'a>(
        cache: &'a mut SvgrCache,
        pool: &'a PixmapPool,
        node: u32,
        (width, height): (u32, u32),
        rendered: &mut usize,
    ) -> &'a Pixmap {
        cache
            .with_subpixmap_cache(
                &node,
                tiny_skia::Transform::identity(),
                pool,
                IntSize::from_wh(width, height).unwrap(),
                |mut pixmap, _| {
                    *rendered += 1;
                    pixmap.fill(tiny_skia::Color::from_rgba8(node as u8, 0, 0, 255));
                    Some(pixmap)
                },
            )
            .unwrap()
    }

    #[test]
    fn pool_allocates_for_the_size_of_the_pixmap() {
        let pool = PixmapPool::new();

        // Was a 2048x2048 buffer of 16 MB.
        let pixmap = PooledPixmap::new(pool.take_or_allocate(1920, 1080).unwrap());
        assert_eq!(pixmap.pixmap.data().len(), 1920 * 1080 * 4);
        assert!(pixmap.capacity >= 1920 * 1080 * 4);
        assert!(pixmap.capacity <= 1920 * 1080 * 4 * 9 / 8);

        let stripe = PooledPixmap::new(pool.take_or_allocate(1100, 50).unwrap());
        assert!(stripe.capacity <= 1100 * 50 * 4 * 9 / 8);
    }

    #[test]
    fn pool_reuses_a_buffer_of_a_close_size_and_clears_it() {
        let pool = PixmapPool::new();

        let mut pixmap = pool.take_or_allocate(500, 400).unwrap();
        pixmap.fill(tiny_skia::Color::WHITE);
        let buffer = pixmap.data().as_ptr();
        pool.release(pixmap);
        assert!(pool.idle_bytes() >= 500 * 400 * 4);

        // A much smaller pixmap does not take the large buffer.
        let small = pool.take_or_allocate(100, 100).unwrap();
        assert_ne!(small.data().as_ptr(), buffer);

        // Modest growth or shrinking to just over half still reuses the buffer.
        let reused = pool.take_or_allocate(510, 400).unwrap();
        assert_eq!(reused.data().as_ptr(), buffer);
        assert_eq!((reused.width(), reused.height()), (510, 400));
        assert!(reused.data().iter().all(|byte| *byte == 0));
        assert_eq!(pool.idle_bytes(), 0);

        pool.release(reused);
        let reused = pool.take_or_allocate(300, 400).unwrap();
        assert_eq!(reused.data().as_ptr(), buffer);
        assert!(reused.data().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn pool_frees_the_oldest_buffers_over_its_budget() {
        let pool = PixmapPool::with_max_idle_bytes(2 * MB);

        for _ in 0..3 {
            let taken: Vec<_> = (0..8)
                .map(|_| pool.take_or_allocate(512, 256).unwrap())
                .collect();
            for pixmap in taken {
                pool.release(pixmap);
            }
            assert!(pool.idle_bytes() <= 2 * MB);
            assert!(pool.idle_bytes() >= MB);
        }

        // A buffer over the budget stays until the next one comes back, its pixmap is in use.
        let large = pool.take_or_allocate(1024, 1024).unwrap();
        let released = pool.release(large);
        assert_eq!(released.width(), 1024);
        assert!(pool.idle_bytes() >= 4 * MB);
        let small = pool.take_or_allocate(16, 16).unwrap();
        pool.release(small);
        assert!(pool.idle_bytes() <= 2 * MB);
    }

    #[test]
    fn pool_keeps_a_bounded_number_of_buffers() {
        let pool = PixmapPool::new();
        let taken: Vec<_> = (0..POOL_MAX_IDLE_PIXMAPS as u32 * 2)
            .map(|_| pool.take_or_allocate(8, 8).unwrap())
            .collect();
        for pixmap in taken {
            pool.release(pixmap);
        }

        let idle = unsafe { &*pool.idle.get() };
        assert_eq!(idle.pixmaps.len(), POOL_MAX_IDLE_PIXMAPS);
    }

    #[test]
    fn lru_cache_stays_within_its_memory_budget() {
        let pool = PixmapPool::with_max_idle_bytes(0);
        let mut cache = SvgrCache::new(100).with_lru_max_bytes(4 * MB);
        let mut rendered = 0;

        // 1 MB each
        for node in 0..20 {
            cached(&mut cache, &pool, node, (512, 512), &mut rendered);
            cached(&mut cache, &pool, node, (512, 512), &mut rendered);
            assert!(cache.lru_cache_bytes() <= 4 * MB);
        }
        assert_eq!(rendered, 40);
        assert!(cache.lru_cache_bytes() >= 3 * MB);

        // The last ones are still there.
        cached(&mut cache, &pool, 19, (512, 512), &mut rendered);
        cached(&mut cache, &pool, 18, (512, 512), &mut rendered);
        assert_eq!(rendered, 40);
        cached(&mut cache, &pool, 0, (512, 512), &mut rendered);
        assert_eq!(rendered, 41);
    }

    #[test]
    fn a_lower_lru_budget_frees_the_pixmaps_over_it() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(100);
        let mut rendered = 0;

        // 1 MB each
        for node in 0..8 {
            cached(&mut cache, &pool, node, (512, 512), &mut rendered);
            cached(&mut cache, &pool, node, (512, 512), &mut rendered);
        }
        assert!(cache.lru_cache_bytes() >= 8 * MB);

        let mut cache = cache.with_lru_max_bytes(3 * MB);
        assert!(cache.lru_cache_bytes() <= 3 * MB);
        assert!(cache.lru_cache_bytes() >= 2 * MB);

        // The most recently used ones stay.
        cached(&mut cache, &pool, 7, (512, 512), &mut rendered);
        assert_eq!(rendered, 16);
        cached(&mut cache, &pool, 0, (512, 512), &mut rendered);
        assert_eq!(rendered, 17);
    }

    #[test]
    fn lru_cache_keeps_the_pixmaps_that_are_used() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(4);
        let mut rendered = 0;

        // A layer drawn on every frame between layers that are drawn once.
        for frame in 0..50 {
            let pixmap = cached(&mut cache, &pool, 0, (64, 64), &mut rendered);
            assert_eq!(pixmap.data()[..4], [0, 0, 0, 255]);
            for node in 0..3 {
                let node = 1 + frame * 3 + node;
                let pixmap = cached(&mut cache, &pool, node, (64, 64), &mut rendered);
                assert_eq!(pixmap.data()[0], node as u8);
            }
        }

        assert_eq!(rendered, 1 + 50 * 3);
    }

    #[test]
    fn pixmap_over_the_lru_budget_is_drawn_but_not_cached() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(4).with_lru_max_bytes(MB);
        let mut rendered = 0;

        for _ in 0..2 {
            let pixmap = cached(&mut cache, &pool, 7, (1024, 512), &mut rendered);
            assert_eq!((pixmap.width(), pixmap.height()), (1024, 512));
            assert_eq!(pixmap.data()[..4], [7, 0, 0, 255]);
        }
        assert_eq!(rendered, 2);
        assert_eq!(cache.lru_cache_bytes(), 0);
    }

    #[test]
    fn evicted_pixmaps_are_reused_by_the_pool() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(2);
        let mut rendered = 0;

        for node in 0..10 {
            cached(&mut cache, &pool, node, (256, 256), &mut rendered);
            cached(&mut cache, &pool, node, (256, 256), &mut rendered);
        }

        // Two in the cache and one that waits in the pool for the next layer.
        assert_eq!(cache.lru_cache_bytes(), 2 * 256 * 256 * 4);
        assert_eq!(pool.idle_bytes(), 256 * 256 * 4);
    }

    #[test]
    fn changing_large_layers_share_a_buffer_and_leave_repeated_layers_cached() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(2);
        let mut rendered = 0;
        let size = (256, 256);

        cached(&mut cache, &pool, 0, size, &mut rendered);
        assert_eq!(cache.lru_cache_bytes(), 0);
        cached(&mut cache, &pool, 0, size, &mut rendered);
        for node in 1..100 {
            let pixels = cached(&mut cache, &pool, node, size, &mut rendered);
            assert_eq!(pixels.data()[0], node as u8);
            assert_eq!(cache.lru_cache_bytes(), 256 * 256 * 4);
            assert_eq!(pool.idle_bytes(), 256 * 256 * 4);
        }
        cached(&mut cache, &pool, 0, size, &mut rendered);
        assert_eq!(rendered, 101);
    }

    #[test]
    fn a_layer_with_a_newly_sampled_image_keeps_its_first_draw() {
        let pool = PixmapPool::new();
        let mut cache = SvgrCache::new(2);
        for _ in 0..3 {
            cache
                .with_subpixmap_cache(
                    &42,
                    tiny_skia::Transform::identity(),
                    &pool,
                    IntSize::from_wh(256, 256).unwrap(),
                    |layer, cache| {
                        assert!(!cache.images.as_mut().unwrap().seen_before(7));
                        Some(layer)
                    },
                )
                .unwrap();
        }
    }

    #[test]
    fn mixed_use_keeps_the_pixels_and_the_accounting() {
        const KB: usize = 1024;
        // Miri runs the same sequence on smaller pixmaps.
        let (unit, lru_budget, idle_budget, steps) = if cfg!(miri) {
            (2, 12 * KB, 8 * KB, 60)
        } else {
            (8, 48 * KB, 40 * KB, 300)
        };

        let pool = PixmapPool::with_max_idle_bytes(idle_budget);
        let mut cache = SvgrCache::new(6).with_lru_max_bytes(lru_budget);
        let mut rendered = 0;
        let mut seed = 0x2545_f491_u32;

        for step in 0..steps {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let node = (seed >> 9) % 20;
            // One layer is over the budget of the cache.
            let size = if node == 19 {
                (unit * 16, unit * 16)
            } else {
                (unit * (1 + node % 7), unit + node % 5 * 13)
            };

            let pixmap = cached(&mut cache, &pool, node, size, &mut rendered);
            assert_eq!((pixmap.width(), pixmap.height()), size);
            let color = [node as u8, 0, 0, 255];
            assert!(pixmap
                .data()
                .iter()
                .enumerate()
                .all(|(index, byte)| *byte == color[index % 4]));

            // A temporary pixmap like the one of a nested clip path.
            if step % 3 == 0 {
                let temporary = pool.take_or_allocate(size.1, size.0).unwrap();
                assert!(temporary.data().iter().all(|byte| *byte == 0));
                pool.release(temporary);
            }

            let lru = cache.lru_cache.as_ref().unwrap();
            let cached_bytes: usize = lru.lru.iter().map(|(_, pixmap)| pixmap.capacity).sum();
            assert_eq!(lru.bytes, cached_bytes);
            assert!(lru.bytes <= lru_budget);
            assert!(lru
                .lru
                .iter()
                .all(|(_, pixmap)| pixmap.capacity >= pixmap.pixmap.data().len()));

            let idle = unsafe { &*pool.idle.get() };
            let idle_bytes: usize = idle.pixmaps.iter().map(|pixmap| pixmap.capacity).sum();
            assert_eq!(idle.bytes, idle_bytes);
            assert!(idle.pixmaps.len() == 1 || idle.bytes <= idle_budget);
        }

        // Layers were evicted and drawn again.
        assert!(rendered > 20);
        assert!(rendered < steps);
    }
}
