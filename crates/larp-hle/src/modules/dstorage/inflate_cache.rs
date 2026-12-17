//! Short-lived working set for ordinary zlib requests. Changing the camera can
//! repeatedly request the same compressed blocks, even when the file data is
//! already in the OS cache. BCPack uses the separate persistent store.
use super::{HRESULT, MEMORY_SOURCE, Request, ZLIB};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

const SHARDS: usize = 16;
const MIB: usize = 1 << 20;
const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    File {
        generation: u64,
        offset: u64,
        bytes: u32,
    },
    Memory([u8; 32]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: Source,
    size: u32,
}

#[derive(Default)]
struct Shard {
    used: usize,
    order: VecDeque<Key>,
    data: HashMap<Key, (Arc<Vec<u8>>, bool)>,
}

impl Shard {
    #[cfg(test)]
    fn clear(&mut self) -> (usize, usize) {
        let entries = self.data.len();
        let bytes = self.used;
        self.data.clear();
        self.order.clear();
        self.used = 0;
        (entries, bytes)
    }

    fn get(&mut self, key: &Key) -> Option<Arc<Vec<u8>>> {
        let (value, used) = self.data.get_mut(key)?;
        *used = true;
        Some(value.clone())
    }

    // Second chance for frequently zoomed assets. A scan of unrelated world
    // data should evict cold entries first. One order entry per live key.
    // Retired values are collected for dropping after the shard lock is released.
    fn insert(
        &mut self,
        key: Key,
        value: Arc<Vec<u8>>,
        budget: usize,
        retired: &mut Vec<Arc<Vec<u8>>>,
    ) {
        let cost = value.capacity();
        if cost > budget || self.data.contains_key(&key) {
            return;
        }
        while self.used + cost > budget || self.order.len() >= MAX_ENTRIES {
            let Some(old) = self.order.pop_front() else {
                return;
            };
            if let Some((_, referenced)) = self.data.get_mut(&old)
                && std::mem::take(referenced)
            {
                self.order.push_back(old);
                continue;
            }
            if let Some((old, _)) = self.data.remove(&old) {
                self.used -= old.capacity();
                // If reserving the retirement list failed, fall back to
                // dropping the evicted Arc here rather than allocating under
                // the shard lock.
                if retired.len() < retired.capacity() {
                    retired.push(old);
                }
            }
        }
        self.order.push_back(key);
        self.used += cost;
        self.data.insert(key, (value, false));
    }
}

fn inflate_uninit(source: &[u8], data: &mut Vec<u8>, size: usize) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    super::stats::timed(super::Phase::Inflate, || {
        debug_assert!(data.is_empty());
        if super::use_libdeflate()
            && let Some(result) = super::DECOMP.with_borrow_mut(|slot| {
                let decoder = slot.as_mut()?;
                Some(decoder.zlib_uninit(source, &mut data.spare_capacity_mut()[..size]))
            })
        {
            let written = result.map_err(|_| super::INVALID_DATA)?;
            if written > size {
                return Err(super::INVALID_DATA);
            }
            // SAFETY: libdeflate returns success only after verifying the
            // stream and initializing exactly this prefix. The unused tail
            // remains outside Vec's length and is never read.
            unsafe { data.set_len(written) };
            return Ok(());
        }

        // zlib-rs requires initialized storage. Use it when explicitly
        // selected or when this thread could not allocate a libdeflate decoder.
        data.resize(size, 0);
        let result = super::inflate_zlib(source, data);
        data.truncate(result.unwrap_or(0));
        result.map(|_| ()).map_err(|_| super::INVALID_DATA)
    })
}

fn budget_mb(ram: Option<u64>) -> usize {
    match ram {
        Some(48..) => 768,
        Some(24..) => 256,
        Some(15..) => 192,
        _ => 0,
    }
}

fn budget() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let mb = std::env::var("LARP_INFLATE_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or_else(|| budget_mb(super::total_ram_gib()))
            .min(2048);
        tracing::info!(mb, "dstorage: decoded zlib working set");
        mb * MIB / SHARDS
    })
}

static CACHE: OnceLock<[Mutex<Shard>; SHARDS]> = OnceLock::new();

fn shards() -> &'static [Mutex<Shard>; SHARDS] {
    CACHE.get_or_init(|| std::array::from_fn(|_| Mutex::default()))
}

pub(super) fn trim_cache() -> (usize, usize) {
    let Some(shards) = CACHE.get() else { return (0, 0) };
    let (mut entries, mut bytes) = (0usize, 0usize);
    for bucket in shards {
        let old = {
            let mut guard = bucket.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        entries += old.data.len();
        bytes += old.used;
        // Drop the decoded buffers after the shard lock is released.
        drop(old);
    }
    (entries, bytes)
}

/// Release disposable decoded blocks after an output allocation fails. In-flight
/// requests own their Arcs and remain valid while the cache gives up its copies.
#[cold]
pub(super) fn release_decoded() {
    let Some(shards) = CACHE.get() else { return };
    for bucket in shards {
        let old = {
            let mut guard = bucket.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        drop(old);
    }
}

thread_local! {
    static RETIRED: std::cell::RefCell<Vec<Arc<Vec<u8>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Reserve retirement storage before taking the shard lock. A thread reuses
/// this bounded Vec, and releases evicted decoded buffers immediately after
/// the lock is dropped.
fn insert_and_collect(bucket: &Mutex<Shard>, key: Key, decoded: &Arc<Vec<u8>>, limit: usize) {
    RETIRED.with_borrow_mut(|retired| {
        debug_assert!(retired.is_empty());
        let _ = retired.try_reserve_exact(MAX_ENTRIES);
        {
            let mut guard = bucket.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(key, decoded.clone(), limit, retired);
        }
        retired.clear();
    });
}

fn allocate_output(
    request: &Request,
    mut reserve: impl FnMut(&mut Vec<u8>, usize) -> Result<(), std::collections::TryReserveError>,
    release: impl FnOnce(),
) -> Result<Vec<u8>, HRESULT> {
    let size = request.destination_size as usize;
    let mut data = Vec::new();
    if reserve(&mut data, size).is_err() {
        // The working set is disposable; give it up before reporting OOM.
        release();
        reserve(&mut data, size).map_err(|_| {
            super::fail(request, super::E_OUTOFMEMORY, "allocating zlib output")
        })?;
    }
    // Keep the allocation uninitialized. libdeflate writes and verifies
    // the prefix before its length is published; zlib-rs initializes its
    // required output slice in the fallback below.
    Ok(data)
}

fn shard(key: &Key) -> &'static Mutex<Shard> {
    let shards = shards();
    let seed = match key.source {
        Source::File {
            generation, offset, ..
        } => offset ^ generation.wrapping_mul(0x9e3779b97f4a7c15),
        Source::Memory(bytes) => u64::from_le_bytes(bytes[..8].try_into().unwrap()),
    };
    &shards[(seed.wrapping_mul(0x9e3779b97f4a7c15) >> 60) as usize]
}

fn count(hit: bool, size: usize, memory: bool) {
    static REPORT: OnceLock<bool> = OnceLock::new();
    if !*REPORT.get_or_init(|| std::env::var("LARP_INFLATE_STATS").as_deref() == Ok("1")) {
        return;
    }
    static REQUESTS: AtomicU64 = AtomicU64::new(0);
    static MEMORY: AtomicU64 = AtomicU64::new(0);
    static HITS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    if hit {
        HITS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size as u64, Relaxed);
    }
    if memory {
        MEMORY.fetch_add(1, Relaxed);
    }
    let requests = REQUESTS.fetch_add(1, Relaxed) + 1;
    if requests % 1024 == 0 {
        tracing::info!(
            requests,
            memory = MEMORY.load(Relaxed),
            hits = HITS.load(Relaxed),
            reused_mb = BYTES.load(Relaxed) >> 20,
            "dstorage: zlib reuse"
        );
    }
}

/// File reads are stable for the life of the open, read-only, FILE_SHARE_READ
/// handle. A new open always receives a fresh generation, even at the same
/// path and object address. Memory sources can be overwritten between reads.
pub(super) fn serve(request: &Request) -> Option<Result<Arc<Vec<u8>>, HRESULT>> {
    if super::memory_pressure::active() {
        return None;
    }
    serve_with_limit(request, budget())
}

fn serve_with_limit(request: &Request, limit: usize) -> Option<Result<Arc<Vec<u8>>, HRESULT>> {
    if request.options != ZLIB && request.options != (ZLIB | MEMORY_SOURCE) {
        return None;
    }
    let size = request.destination_size;
    if !(4096..=4 * 1024 * 1024).contains(&size)
        || size as usize > limit
        || request.source_size == 0
        || request.source.is_null()
    {
        return None;
    }
    let memory = request.options & MEMORY_SOURCE != 0;
    let source = if memory {
        // SAFETY: request validation and lifetime are the same as read_source.
        let bytes = unsafe {
            std::slice::from_raw_parts(request.source.cast::<u8>(), request.source_size as usize)
        };
        Source::Memory(*blake3::hash(bytes).as_bytes())
    } else {
        // SAFETY: file reference is held by this worker until completion.
        let file = unsafe { &*request.source.cast::<super::Instance<super::File>>() };
        Source::File {
            generation: file.state.generation,
            offset: request.offset,
            bytes: request.source_size,
        }
    };
    let key = Key { source, size };
    let bucket = shard(&key);
    let hit = bucket.lock().unwrap_or_else(|e| e.into_inner()).get(&key);
    count(hit.is_some(), size as usize, memory);
    if let Some(data) = hit {
        return Some(Ok(data));
    }
    // No lock held during I/O, decoding or copying to the title. Cache only
    // successful results, and never remember uninitialised destination tails.
    Some((|| {
        // Keep this speculative path quiet on failure: execute() retries
        // through the ordinary decoder, which reports the final error once.
        let compressed = super::read_source(request)?;
        let mut data = allocate_output(request, Vec::try_reserve_exact, release_decoded)?;
        inflate_uninit(&compressed, &mut data, size as usize)?;

        let decoded = Arc::new(data);
        insert_and_collect(bucket, key, &decoded, limit);
        Ok(decoded)
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(i: u64) -> Key {
        Key {
            source: Source::File {
                generation: i,
                offset: 0,
                bytes: 4,
            },
            size: 8,
        }
    }

    #[test]
    fn clear_releases_cache_ownership_without_invalidating_live_results() {
        let mut cache = Shard::default();
        let mut retired = Vec::new();
        cache.insert(key(1), Arc::new(vec![7; 8]), 16, &mut retired);
        let live = cache.get(&key(1)).unwrap();
        assert_eq!(cache.clear(), (1, 8));
        assert_eq!(cache.used, 0);
        assert!(cache.order.is_empty());
        assert!(cache.get(&key(1)).is_none());
        assert_eq!(live.as_slice(), &[7; 8]);
    }

    #[test]
    fn clock_keeps_hot_entries_and_active_copies_survive_eviction() {
        let mut cache = Shard::default();
        let mut retired = Vec::new();
        for i in 0..2 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16, &mut retired);
        }
        let hold = cache.get(&key(0)).unwrap();
        cache.insert(key(2), Arc::new(vec![2; 8]), 16, &mut retired);
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(0)).is_some());
        for i in 3..9 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16, &mut retired);
            retired.clear();
        }
        assert_eq!(hold.as_slice(), &[0; 8]);
        assert_eq!(cache.used, 16);
    }
    #[test]
    fn default_budget_scales_conservatively_with_physical_ram() {
        assert_eq!(budget_mb(None), 0);
        assert_eq!(budget_mb(Some(8)), 0);
        assert_eq!(budget_mb(Some(14)), 0);
        assert_eq!(budget_mb(Some(15)), 192);
        assert_eq!(budget_mb(Some(23)), 192);
        assert_eq!(budget_mb(Some(24)), 256);
        assert_eq!(budget_mb(Some(47)), 256);
        assert_eq!(budget_mb(Some(48)), 768);
    }

    #[test]
    fn concurrent_misses_cannot_double_charge_or_override_a_value() {
        let mut cache = Shard::default();
        let mut retired = Vec::new();
        for _ in 0..4 {
            cache.insert(key(1), Arc::new(vec![3; 8]), 8, &mut retired);
        }
        assert_eq!((cache.used, cache.order.len()), (8, 1));
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&Key { size: 7, ..key(1) }).is_none());
        cache.insert(key(3), Arc::new(vec![0; 9]), 8, &mut retired);
        assert!(cache.get(&key(1)).is_some());
        assert_eq!(budget_mb(Some(8)), 0);
    }

    #[test]
    fn repeated_decode_matches_bytes_and_never_reuses_a_mutated_memory_source() {
        // Two equal-size compressed streams at the same address, shorter than
        // the destination. A cache hit must not change either written length.
        let mut src: [u8; 28] = [
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 255, 173, 16, 61,
        ];
        let mut req = Request {
            options: ZLIB | MEMORY_SOURCE,
            source: src.as_ptr().cast(),
            offset: 0,
            source_size: src.len() as u32,
            destination_size: 8192,
            intermediate_size: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        assert!(serve_with_limit(&req, 0).is_none());
        let first = serve_with_limit(&req, MIB).unwrap().unwrap();
        let again = serve_with_limit(&req, MIB).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.as_slice(), &[0x41; 4096]);
        src.copy_from_slice(&[
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 110, 239, 31, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 15, 60, 32, 61,
        ]);
        req.source = src.as_ptr().cast();
        let changed = serve_with_limit(&req, MIB).unwrap().unwrap();
        assert_eq!(changed.as_slice(), &[0x42; 4096]);
        req.options |= super::super::BCPACK;
        assert!(serve_with_limit(&req, MIB).is_none());
    }

    #[test]
    fn uninitialized_decode_publishes_only_the_verified_prefix() {
        const HELLO: [u8; 19] = [
            0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08,
            0xb1, 0x00, 0x00, 0x00,
        ];
        let expected = b"hello hello hello hello";

        let mut data = Vec::new();
        data.try_reserve_exact(32).unwrap();
        inflate_uninit(&HELLO, &mut data, 32).unwrap();
        assert_eq!(data, expected);

        let mut bad = HELLO;
        bad[15] ^= 1;
        let mut failed = Vec::new();
        failed.try_reserve_exact(32).unwrap();
        assert_eq!(inflate_uninit(&bad, &mut failed, 32), Err(super::super::INVALID_DATA));
        assert!(failed.is_empty(), "partially written output must not become a Vec prefix");

        let mut short = Vec::new();
        short.try_reserve_exact(22).unwrap();
        assert_eq!(inflate_uninit(&HELLO, &mut short, 22), Err(super::super::INVALID_DATA));
        assert!(short.is_empty());
    }

    #[test]
    fn source_ranges_and_output_limits_distinguish_entries() {
        let original = key(1);
        let mut other = original;
        if let Source::File { ref mut offset, .. } = other.source {
            *offset = 65536;
        }
        assert_ne!(original, other);
        if let Source::File {
            ref mut offset,
            ref mut bytes,
            ..
        } = other.source
        {
            *offset = 0;
            *bytes += 1;
        }
        assert_ne!(original, other);
        assert_ne!(original, key(2));
    }
}
