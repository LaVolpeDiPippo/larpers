//! Host buffers cut from heaps of ours, for the buffers a frame makes and
//! lets go.
//!
//! A committed buffer is an allocation of the graphics kernel's on
//! Microsoft's runtime (`crate::made`): made and freed every frame by the
//! hundred, they keep the card at paging work. A placed buffer is a piece of
//! a heap that stays: making one maps nothing, and letting it go gives its
//! piece back for the next. vkd3d-proton cuts its buffers so by itself.
//!
//! A piece is whole multiples of 64 KiB, the alignment D3D12 places a
//! buffer on; it is given back when the host destroys the buffer, by a
//! private-data object of the buffer's that the host releases then (as
//! `crate::host`'s `Gone`). The layer lets a buffer go only once the
//! submissions that name it have finished (`crate::host::retire`, a list's
//! reset), so a piece is never taken again while the card may use it.
//!
//! What a piece holds when it is taken again is what the buffer before it
//! held: a committed buffer starts zeroed, a placed one does not. So only
//! buffers whose taker writes every byte it reads later are cut here: upload
//! memory the CPU fills, read-back buffers a copy fills, ray tracing's
//! structures, scratch, decoded inputs, instance arrays and compacted sizes
//! (zeroed by their maker), and a list's indirect arguments. Host copies of
//! title memory, which are read where nothing was written, stay committed
//! (the fed graphics heap's is placed over a heap of its own, new and
//! zeroed: `Host::uav_buffer_in_heap`).
//!
//! A piece may also be taken with no buffer in it ([`Tiles`]): the memory
//! that tiles of a reserved buffer are mapped to, ray tracing's structure
//! memory and positions' pool (`crate::sparse`), whose takers write every
//! byte before it is read too.
//!
//! **Heaps go back.** A piece is taken from the fullest heap that has room
//! for it, so that pieces gather in few heaps and the others empty. A heap
//! with every piece free is released, but for one spare of each kind kept
//! empty for the next buffers: made and let go every frame, they would
//! otherwise make and release a heap at the boundary, also while the card's
//! use is past the layer's target, where it stays on a small card. So
//! memory the reserved buffers give back is the card's again, but for one
//! heap. A heap's number stays its own while it lives (pieces name it); a released
//! one's number is taken by the next heap made. Releasing is safe once every
//! piece is free: a buffer's piece is given back when the host destroys the
//! buffer, and a [`Tiles`] only once no tile is mapped to it and no
//! submission may use it.
//!
//! **The lock.** `POOLS` protects the table of heaps and their free pieces.
//! The driver call that makes a heap is made with no lock held; the heap is
//! installed under the lock afterwards, its number looked for again there
//! ([`take`]). A heap is released after the lock is let go ([`put_back`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// A heap's size, and the largest buffer cut from one (larger ones are
/// committed, as before).
const HEAP: u64 = 128 << 20;
/// Smaller PC-side heaps avoid retaining mostly-empty ReadBack/Shared reserves.
const SMALL_PC_HEAP: u64 = 32 << 20;
/// Keep upload heaps at least 64 MiB on smaller adapters to avoid excess churn.
const SMALL_UPLOAD_HEAP: u64 = 64 << 20;
/// Smaller cards use 32 MiB card heaps so empty heaps can return VRAM sooner.
const SMALL_CARD_LIMIT: u64 = 14 << 30;
/// Upload heaps use the smaller policy only below 10 GiB dedicated VRAM.
const SMALL_UPLOAD_LIMIT: u64 = 10 << 30;
const MOST: u64 = 32 << 20;
/// What a buffer is placed on (`D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT`).
const STEP: u64 = 64 << 10;
const FIXED_TILE_HEAP: u64 = 4 << 20;
const SPARE_IDLE_MS: u64 = 5_000;
/// Keep an emptied RX 9060 fixed-tile heap alive and out of reuse briefly
/// after its final sparse mapping is retired.
const RX9060_FIXED_TILE_QUARANTINE_MS: u64 = 5_000;
/// A small, reusable cache after the quarantine has elapsed (4 * 4 MiB).
const RX9060_FIXED_TILE_SPARES: usize = 4;
const RX9060_FIXED_TILE_PRESSURE_SPARES: usize = 1;

/// Where a buffer's memory is and how it is reached.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Kind {
    /// The card's memory; shaders may write it.
    Card = 0,
    /// Upload memory, mapped for writing.
    Upload = 1,
    /// Read-back memory.
    ReadBack = 2,
    /// System memory the CPU maps (write-back) and shaders read and write
    /// (`Host::shared_buffer`'s).
    Shared = 3,
    /// Small dedicated heaps for ray-tracing tiles that never move.
    CardTilesFixed = 4,
}

fn card_heap_override(raw: Option<&str>) -> Option<u64> {
    match raw?.trim() {
        "32" => Some(32 << 20),
        "64" => Some(64 << 20),
        "128" => Some(128 << 20),
        _ => None,
    }
}

fn card_heap_size_for(dedicated_vram: u64, override_size: Option<u64>) -> u64 {
    override_size.unwrap_or_else(|| {
        if dedicated_vram != 0 && dedicated_vram < SMALL_CARD_LIMIT {
            SMALL_PC_HEAP
        } else {
            HEAP
        }
    })
}

fn upload_heap_size_for(dedicated_vram: u64) -> u64 {
    if dedicated_vram != 0 && dedicated_vram < SMALL_UPLOAD_LIMIT {
        SMALL_UPLOAD_HEAP
    } else {
        HEAP
    }
}

fn card_heap_size() -> u64 {
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let dedicated_vram = crate::host::host().map_or(0, |host| host.dedicated_video_memory());
        let raw = std::env::var("LARP_CARD_HEAP_MB").ok();
        let override_size = card_heap_override(raw.as_deref());
        if let Some(raw) = raw.as_deref()
            && override_size.is_none()
        {
            tracing::warn!(value = raw, "LARP_CARD_HEAP_MB expects 32, 64 or 128; using automatic sizing");
        }
        let size = card_heap_size_for(dedicated_vram, override_size);
        tracing::info!(
            dedicated_vram_mb = dedicated_vram >> 20,
            heap_mb = size >> 20,
            "card buffer heap size selected"
        );
        size
    })
}

fn upload_heap_size() -> u64 {
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let dedicated_vram = crate::host::host().map_or(0, |host| host.dedicated_video_memory());
        let size = upload_heap_size_for(dedicated_vram);
        tracing::info!(
            dedicated_vram_mb = dedicated_vram >> 20,
            heap_mb = size >> 20,
            "upload buffer heap size selected"
        );
        size
    })
}

impl Kind {
    /// Where its heaps lie, for `crate::hostmem`.
    fn place(self) -> crate::hostmem::Place {
        if matches!(self, Kind::Card | Kind::CardTilesFixed) {
            crate::hostmem::Place::Card
        } else {
            crate::hostmem::Place::Pc
        }
    }

    fn heap_size(self) -> u64 {
        match self {
            Kind::Card => card_heap_size(),
            Kind::Upload => upload_heap_size(),
            Kind::CardTilesFixed => FIXED_TILE_HEAP,
            Kind::ReadBack | Kind::Shared => SMALL_PC_HEAP,
        }
    }
}

struct Heap {
    heap: ID3D12Heap,
    /// This kind's heap size (fixed ray-tracing tiles use 4 MiB).
    size: u64,
    /// Free pieces: offset to length, none touching another.
    free: BTreeMap<u64, u64>,
    /// Their bytes.
    free_bytes: u64,
    /// When a heap became completely free.
    empty_since: Option<u64>,
}

impl Heap {
    fn empty(&self) -> bool {
        self.free_bytes == self.size
    }
}

#[derive(Default)]
struct Pool {
    /// By number; `None`: released, the number free for the next heap made.
    heaps: Vec<Option<Heap>>,
    growth: Growth,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Growth {
    #[default]
    Ready,
    RetryAfter(u64),
    Unsupported,
}

impl Growth {
    fn allowed(self, now: u64) -> bool {
        match self {
            Self::Ready => true,
            Self::RetryAfter(deadline) => now >= deadline,
            Self::Unsupported => false,
        }
    }

    fn failed(self, error: Option<HRESULT>, now: u64) -> Self {
        if self != Self::Unsupported && error.is_some_and(|code| code.0 == crate::object::E_OUTOFMEMORY) {
            Self::RetryAfter(now.saturating_add(1_000))
        } else {
            Self::Unsupported
        }
    }
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Pool {}

const KINDS: usize = 5;
static POOLS: Mutex<[Pool; KINDS]> = Mutex::new([const {
    Pool { heaps: Vec::new(), growth: Growth::Ready }
}; KINDS]);

/// Buffers placed, buffers given back, pieces lost (a buffer that took no
/// private data), heaps released.
static COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn pools() -> std::sync::MutexGuard<'static, [Pool; KINDS]> {
    POOLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A piece of `len` bytes of a heap of `kind`: the heap, its number and the
/// offset. Taken from the fullest heap with a free piece that long (module
/// comment, "Heaps go back"), first fit within it; a heap is made when none
/// has room.
///
/// `POOLS` protects the table only: the heap is made with no lock held, so
/// that a creation (a driver call of 128 MiB) never holds up the buffers the
/// host gives back ([`put_back`]) or another take that finds room. The made
/// heap is then installed under the lock, in a free number looked for again
/// (one may have been released meanwhile), with its first piece cut from it.
/// A heap is in `POOLS` only once installed, so nothing cuts from it or
/// releases it before. Two takes short of room at once make a heap each; one
/// that empties goes by the rule for empty heaps, as any other.
fn needs_room(pool: &Pool) -> bool {
    pool.growth == Growth::Ready
        && !PRESSURE.load(std::sync::atomic::Ordering::Relaxed)
        && pool.heaps.iter().flatten()
            .flat_map(|heap| heap.free.values())
            .map(|bytes| bytes / MOST)
            .sum::<u64>() < 2
}

static GROWTH: [Mutex<()>; KINDS] = [const { Mutex::new(()) }; KINDS];
static UPLOAD_GROWTH: crate::refill::Refill = crate::refill::Refill::new();
const UPLOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
const UPLOAD_LIMIT: usize = 2;
const UPLOAD_IDLE_MS: u64 = 10_000;
static PRESSURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn request_upload_growth(device: &ID3D12Device) {
    use std::sync::{mpsc, OnceLock};
    static WORKER: OnceLock<Option<mpsc::SyncSender<()>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(1);
        let device = device.clone();
        let work = move || {
            while rx.recv().is_ok() {
                let Some(_growth) = UPLOAD_GROWTH.begin(UPLOAD_WAIT) else { continue };
                if needs_room(&pools()[Kind::Upload as usize]) {
                    let _ = grow(&device, Kind::Upload, 0);
                }
            }
        };
        std::thread::Builder::new().name("larp-upload-heaps".into()).spawn(work).ok().map(|_| tx)
    });
    if let Some(tx) = worker {
        let _ = tx.try_send(());
    }
}

fn trim_upload(empty: usize, since: Option<u64>, now: u64, pressure: bool) -> bool {
    pressure || (empty > UPLOAD_LIMIT && since.is_some_and(|time| now.saturating_sub(time) >= UPLOAD_IDLE_MS))
}

/// Run infrequently from allocation/return paths. Keep at most two empty
/// upload heaps (256 MiB with the normal heap size), but return them promptly
/// under shared-memory or physical-RAM pressure. RX 9060's fixed ray-tracing
/// heaps also pass through here so their short quarantine works independently
/// of the upload-heap tuning flags.
fn second() {
    let fixed_tile_quarantine = crate::perf_flags::fixed_tile_quarantine();
    if !crate::perf_flags::upload_heap_retain()
        && !crate::perf_flags::heap_grow_one()
        && !crate::perf_flags::trim_list_buffers()
        && !fixed_tile_quarantine
    {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let previous = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(previous) < 1_000
        || LAST.compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }

    // The host's once-per-second memory controller already combines the
    // physical-RAM floor with the DXGI non-local budget and applies hysteresis.
    let pressure = crate::host::host_memory_pressure() || !crate::host::host_ram_ok();
    PRESSURE.store(pressure, std::sync::atomic::Ordering::Relaxed);
    let fixed_tile_pressure = pressure
        || crate::cardmem::figures().is_some_and(|figures| figures.used >= figures.target());
    if crate::perf_flags::upload_heap_retain() {
        let mut retired = Vec::new();
        {
            let mut pools = pools();
            let pool = &mut pools[Kind::Upload as usize];
            let empty = pool.heaps.iter().flatten().filter(|heap| heap.empty()).count();
            for slot in &mut pool.heaps {
                if slot.as_ref().is_some_and(|heap| heap.empty() && trim_upload(empty, heap.empty_since, now, pressure)) {
                    if let Some(heap) = slot.take() {
                        retired.push(heap);
                    }
                    if !pressure {
                        break;
                    }
                }
            }
        }
        retire_uploads(retired);
    }
    trim_idle_card_spare();
    if fixed_tile_pressure && crate::perf_flags::trim_list_buffers() {
        // Keep recently returned chunks warm, but release cold GPU-backed
        // scratch allocations once the card approaches its working target.
        crate::host::trim_idle_list_buffers(now, SPARE_IDLE_MS);
    }
    if fixed_tile_quarantine {
        trim_rx9060_fixed_tile_spares(now, fixed_tile_pressure);
    }
}

/// Release driver heaps away from the render/present path when possible.
fn retire_heaps(heaps: Vec<(Kind, Heap)>) {
    use std::sync::{mpsc, OnceLock};
    static REAPER: OnceLock<Option<mpsc::SyncSender<Vec<(Kind, Heap)>>>> = OnceLock::new();
    let release_all = |batch: Vec<(Kind, Heap)>| {
        for (kind, heap) in batch {
            release(kind, Some(heap));
        }
    };
    let worker = REAPER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("larp-heap-release".into())
            .spawn(move || rx.into_iter().for_each(release_all)).ok().map(|_| tx)
    });
    match worker {
        Some(tx) => match tx.try_send(heaps) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(batch) | mpsc::TrySendError::Disconnected(batch)) => release_all(batch),
        },
        None => release_all(heaps),
    }
}

fn retire_uploads(heaps: Vec<Heap>) {
    if !heaps.is_empty() {
        retire_heaps(heaps.into_iter().map(|heap| (Kind::Upload, heap)).collect());
    }
}

/// Release one cold, completely empty PC-side spare per pool. This is a
/// nonblocking sweep: a busy allocator is skipped, and destruction happens
/// on the heap-release worker rather than the render/submission thread.
pub(crate) fn trim_idle_pc_spares(now: u64) {
    let released = {
        let Ok(mut pools) = POOLS.try_lock() else { return };
        let mut released = Vec::new();
        for kind in [Kind::ReadBack, Kind::Shared] {
            let pool = &mut pools[kind as usize];
            // Growth backoff concerns new heaps, not whether an already-empty
            // heap can safely be returned to Windows.
            let index = pool.heaps.iter().position(|slot| {
                slot.as_ref().is_some_and(|heap| {
                    heap.empty() && pc_spare_idle(heap.empty_since, now)
                })
            });
            if let Some(index) = index
                && let Some(heap) = pool.heaps[index].take()
            {
                released.push((kind, heap));
            }
        }
        released
    };
    if !released.is_empty() {
        retire_heaps(released);
    }
}

fn pc_spare_idle(empty_since: Option<u64>, now: u64) -> bool {
    empty_since.is_some_and(|since| now.saturating_sub(since) >= UPLOAD_IDLE_MS)
}

#[track_caller]
fn take(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    second();
    let one = crate::perf_flags::heap_grow_one();
    // Only an outer None is a miss. Some(None) preserves the pool's OOM
    // backoff/refusal without trying to grow or waiting on another caller.
    let available = || {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let now = crate::host::now_ms();
        let quarantine_fixed = kind == Kind::CardTilesFixed && crate::perf_flags::fixed_tile_quarantine();
        let fullest = pool.heaps.iter().enumerate().filter_map(|(i, heap)| {
            let heap = heap.as_ref()?;
            if quarantine_fixed && !rx9060_fixed_tile_reusable(heap.empty_since, now) {
                return None;
            }
            let (&at, &bytes) = heap.free.iter().find(|&(_, &bytes)| bytes >= len)?;
            Some((heap.free_bytes, i, at, bytes))
        }).min_by_key(|&(free, ..)| free);
        if let Some((_, i, at, bytes)) = fullest
            && let Some(heap) = pool.heaps[i].as_mut()
        {
            heap.free.remove(&at);
            if bytes > len {
                heap.free.insert(at + len, bytes - len);
            }
            heap.free_bytes -= len;
            heap.empty_since = None;
            let result = (heap.heap.clone(), i, at);
            let ahead = one && kind == Kind::Upload && len >= MOST / 2 && needs_room(pool);
            return Some(Some((result, ahead)));
        }
        (pool.growth != Growth::Ready && !pool.growth.allowed(crate::host::now_ms())).then_some(None)
    };
    let make = || {
        let made = grow(device, kind, len)?;
        let ahead = one && kind == Kind::Upload && len >= MOST / 2
            && kind.heap_size().saturating_sub(len) < 2 * MOST;
        Some((made, ahead))
    };
    let (piece, ahead) = take_or_grow(kind, one, available, make)?;
    if ahead {
        request_upload_growth(device);
    }
    Some(piece)
}

/// Serialize only upload-heap growth. Other heap kinds keep their existing
/// per-kind lock and backoff behavior.
fn take_or_grow<T>(
    kind: Kind,
    one: bool,
    available: impl Fn() -> Option<Option<T>>,
    make: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if !one {
        available().unwrap_or_else(make)
    } else if kind == Kind::Upload {
        UPLOAD_GROWTH.get_or_grow(UPLOAD_WAIT, available, make)
    } else {
        available().unwrap_or_else(|| {
            let _growth = GROWTH[kind as usize].lock().unwrap_or_else(|e| e.into_inner());
            available().unwrap_or_else(make)
        })
    }
}

/// A zero-length growth installs a spare and never changes the pool's
/// failure state; ordinary allocations apply a short OOM backoff.
fn grow(device: &ID3D12Device, kind: Kind, len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    let size = kind.heap_size();
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: match kind {
            Kind::Card | Kind::CardTilesFixed => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Kind::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            Kind::ReadBack => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
            Kind::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { device.CreateHeap(&desc, &mut heap) };
    let error = made.as_ref().err().map(|error| error.code());
    let Some(heap) = made.ok().and(heap) else {
        if len == 0 { return None; }
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let previous = pool.growth;
        pool.growth = previous.failed(error, crate::host::now_ms());
        let state = pool.growth;
        drop(pools);
        if previous == Growth::Ready || (previous != state && state == Growth::Unsupported) {
            tracing::warn!(kind = kind as usize, ?error, ?state, "heap growth failed; falling back to committed buffers");
        }
        return None;
    };
    crate::made::at("heap of placed buffers", size);
    crate::hostmem::heap_of_pieces(kind.place(), size);
    crate::residency_priority::set_heap(
        device,
        &heap,
        if matches!(kind, Kind::Card | Kind::CardTilesFixed) {
            crate::residency_priority::Priority::Critical
        } else {
            crate::residency_priority::Priority::Low
        },
    );
    crate::host::name(&heap, || "a heap of placed buffers".into());
    let mut free = BTreeMap::new();
    if size > len {
        free.insert(len, size - len);
    }
    let made = Heap {
        heap: heap.clone(),
        size,
        free,
        free_bytes: size - len,
        empty_since: (len == 0).then(crate::host::now_ms),
    };
    let mut pools = pools();
    let pool = &mut pools[kind as usize];
    if len != 0 && matches!(pool.growth, Growth::RetryAfter(_)) {
        pool.growth = Growth::Ready;
    }
    let number = match pool.heaps.iter().position(Option::is_none) {
        Some(i) => {
            pool.heaps[i] = Some(made);
            i
        }
        None => {
            pool.heaps.push(Some(made));
            pool.heaps.len() - 1
        }
    };
    Some((heap, number, 0))
}

/// Gives a placed buffer's piece back ([`put_back`]), counted.
fn give(kind: Kind, heap: usize, at: u64, len: u64) {
    put_back(kind, heap, at, len);
    COUNT[1].fetch_add(1, Ordering::Relaxed);
}

/// A piece free again: joined with the free pieces beside it. A heap it
/// leaves empty is released unless it is its kind's spare (module comment,
/// "Heaps go back").
fn put_back(kind: Kind, heap: usize, mut at: u64, mut len: u64) {
    second();
    let retain = kind == Kind::Upload && crate::perf_flags::upload_heap_retain();
    let released = {
        let mut pools = pools();
        let pool = &mut pools[kind as usize];
        let heap_index = heap;
        let Some(Some(h)) = pool.heaps.get_mut(heap) else { return };
        h.free_bytes += len;
        if let Some((&before, &n)) = h.free.range(..at).next_back()
            && before + n == at
        {
            h.free.remove(&before);
            at = before;
            len += n;
        }
        if let Some(&n) = h.free.get(&(at + len)) {
            h.free.remove(&(at + len));
            len += n;
        }
        h.free.insert(at, len);
        if !h.empty() {
            return;
        }
        let quarantine_fixed = kind == Kind::CardTilesFixed && crate::perf_flags::fixed_tile_quarantine();
        if matches!(kind, Kind::Card | Kind::ReadBack | Kind::Shared) || retain || quarantine_fixed {
            h.empty_since = Some(crate::host::now_ms());
        }
        // Never destroy a just-emptied RX 9060 fixed-tile heap in the return
        // path. The driver may still be retiring sparse-tile translations
        // after the host fence; the bounded, aged sweep below releases it.
        if quarantine_fixed {
            None
        } else {
            if retain && pool.heaps.iter().flatten().filter(|heap| heap.empty()).count() <= UPLOAD_LIMIT {
                return;
            }
            if pool.heaps.iter().enumerate().any(|(i, heap)| i != heap_index && heap.as_ref().is_some_and(Heap::empty)) {
                pool.heaps[heap_index].take()
            } else {
                None
            }
        }
    };
    // Drop the resource heap outside the allocator lock.
    release(kind, released);
}

fn release(kind: Kind, released: Option<Heap>) {
    if let Some(heap) = released {
        crate::hostmem::heap_of_pieces_gone(kind.place(), heap.size);
        COUNT[3].fetch_add(1, Ordering::Relaxed);
        drop(heap);
    }
}

fn spare_idle(empty_since: Option<u64>, now: u64) -> bool {
    empty_since.is_some_and(|since| now.saturating_sub(since) >= SPARE_IDLE_MS)
}

/// Empty RX 9060 fixed-tile heaps cannot be reused until their quarantine has
/// elapsed. Non-empty heaps (None) and all other adapters retain the old path.
fn rx9060_fixed_tile_reusable(empty_since: Option<u64>, now: u64) -> bool {
    empty_since.is_none_or(|since| now.saturating_sub(since) >= RX9060_FIXED_TILE_QUARANTINE_MS)
}

/// Which old empty heaps to release: keep the newest requested number of idle spares.
fn rx9060_fixed_tile_retire_indices(mut idle: Vec<(u64, usize)>, keep: usize) -> Vec<usize> {
    idle.sort_unstable_by_key(|&(since, index)| (since, index));
    let retire = idle.len().saturating_sub(keep);
    idle.into_iter().take(retire).map(|(_, index)| index).collect()
}

/// Release only aged, completely empty fixed-tile heaps. The five-second
/// quarantine never shrinks: pressure reduces only the reusable spare count.
fn trim_rx9060_fixed_tile_spares(now: u64, pressure: bool) {
    let idle_ms = RX9060_FIXED_TILE_QUARANTINE_MS;
    let keep = if pressure {
        RX9060_FIXED_TILE_PRESSURE_SPARES
    } else {
        RX9060_FIXED_TILE_SPARES
    };
    let released = {
        let mut pools = pools();
        let pool = &mut pools[Kind::CardTilesFixed as usize];
        let idle: Vec<(u64, usize)> = pool.heaps.iter().enumerate().filter_map(|(index, slot)| {
            let heap = slot.as_ref()?;
            if !heap.empty() {
                return None;
            }
            let since = heap.empty_since?;
            (now.saturating_sub(since) >= idle_ms).then_some((since, index))
        }).collect();
        rx9060_fixed_tile_retire_indices(idle, keep)
            .into_iter()
            .filter_map(|index| pool.heaps.get_mut(index).and_then(Option::take))
            .collect::<Vec<_>>()
    };
    for heap in released {
        release(Kind::CardTilesFixed, Some(heap));
    }
}

/// Return a cold, empty card heap to VRAM when the allocator reports a
/// tight local budget. A racing take clears the idle marker under this lock.
pub(crate) fn trim_idle_card_spare() {
    let Some(figures) = crate::cardmem::figures() else { return };
    if figures.used < figures.target() {
        return;
    }
    let now = crate::host::now_ms();
    let released = {
        let mut pools = pools();
        pools[Kind::Card as usize].heaps.iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|heap| spare_idle(heap.empty_since, now)))
            .and_then(Option::take)
    };
    release(Kind::Card, released);
}

/// The piece a placed buffer lies in, given back when the host destroys the
/// buffer: private data of the buffer, a minimal COM object (its first
/// field the table of `IUnknown`'s three methods). Its bytes are counted in
/// `pool` (`crate::hostmem`) while it is taken.
#[repr(C)]
struct Piece {
    methods: &'static Methods,
    refs: AtomicU32,
    pool: crate::hostmem::Pool,
    kind: Kind,
    heap: usize,
    at: u64,
    len: u64,
}

#[repr(C)]
struct Methods {
    query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

static METHODS: Methods = Methods { query: Piece::query, add_ref: Piece::add_ref, release: Piece::release };

/// The key of a [`Piece`] in a buffer's private data.
const KEY: GUID = GUID::from_u128(0x8f3a_2c51_6d0b_4e7a_9c14_5b2e_71d8_a6f3);

impl Piece {
    unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: the caller's pointers; `this` is a live `Piece`.
        unsafe {
            if !iid.is_null() && *iid == IUnknown::IID {
                Piece::add_ref(this);
                *out = this;
                return windows::Win32::Foundation::S_OK;
            }
            *out = std::ptr::null_mut();
        }
        windows::Win32::Foundation::E_NOINTERFACE
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        unsafe { &*this.cast::<Piece>() }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: a live `Piece`.
        let left = unsafe { &*this.cast::<Piece>() }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            // SAFETY: the last reference: made by `Box::into_raw` in `buffer`.
            let piece = unsafe { Box::from_raw(this.cast::<Piece>()) };
            crate::hostmem::piece_back(piece.pool, piece.kind.place(), piece.len);
            give(piece.kind, piece.heap, piece.at, piece.len);
        }
        left
    }
}

/// A buffer of `size` bytes of `kind` for `pool`, placed in a heap of ours,
/// starting in `state` with `flags`; `None` where it is too large for one
/// or no heap can be made (the caller makes a committed one, as before).
/// Its bytes are not zeroed.
#[track_caller]
pub(crate) fn buffer(
    device: &ID3D12Device,
    kind: Kind,
    pool: crate::hostmem::Pool,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let len = size.max(1).next_multiple_of(STEP);
    if len > MOST {
        return None;
    }
    let (heap, number, at) = take(device, kind, len)?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a heap of ours and a piece of it nothing else lies in.
    let placed = unsafe { device.CreatePlacedResource(&heap, at, &desc, state, None, &mut made) };
    let Some(buffer) = placed.as_ref().ok().and(made) else {
        give(kind, number, at, len);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = ?placed.err(),
                size,
                kind = kind as usize,
                "a buffer could not be placed in a heap of ours: committed instead (said once)"
            );
        });
        return None;
    };
    let piece = Box::into_raw(Box::new(Piece {
        methods: &METHODS,
        refs: AtomicU32::new(1),
        pool,
        kind,
        heap: number,
        at,
        len,
    }));
    // SAFETY: a COM object of ours, its first field its method table; the
    // `IUnknown` made here owns the reference it was made with.
    let unknown = unsafe { IUnknown::from_raw(piece.cast()) };
    // SAFETY: a plain call on a live buffer; the host takes a reference of
    // its own, and releases it when it destroys the buffer.
    if unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) }.is_err() {
        // The piece is given back when `unknown` goes, right here: keep it
        // out of the heap instead, so that nothing else is placed in it
        // while this buffer lives.
        std::mem::forget(unknown);
        COUNT[2].fetch_add(1, Ordering::Relaxed);
    }
    // Counted while taken; a lost piece stays counted, as it stays taken.
    crate::hostmem::piece(pool, kind.place(), len);
    COUNT[0].fetch_add(1, Ordering::Relaxed);
    Some(buffer)
}

/// A piece of a heap of ours with no buffer placed in it: memory that tiles of a reserved
/// resource are mapped to (`crate::sparse`). Counted in its pool (`crate::hostmem`) while it is
/// held, and given back when it is dropped: its holder drops it only once no tile is mapped to
/// it and no submission that may use it is running, so a piece is never another buffer's while
/// the card may reach it through a mapping.
/// A piece that was one buffer's is another's only in a later submission: D3D12 needs no
/// aliasing barrier there ("the synchronization definition of ExecuteCommandLists is equivalent
/// to an aliasing barrier", `CreatePlacedResource`), and a buffer needs no initialization.
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    kind: Kind,
    pool: crate::hostmem::Pool,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on 64 KiB, a tile's size).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

impl Drop for Tiles {
    fn drop(&mut self) {
        crate::hostmem::piece_back(self.pool, self.kind.place(), self.len);
        put_back(self.kind, self.number, self.at, self.len);
    }
}

/// Small ray-tracing structures and position-pool tiles never move. Keep
/// their frees out of the 128 MiB frame-buffer heaps.
fn fixed_kind(kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Kind {
    match kind {
        Kind::Card if matches!(pool, crate::hostmem::Pool::RayTracing) && len <= FIXED_TILE_HEAP => Kind::CardTilesFixed,
        kind => kind,
    }
}

/// A piece of `len` bytes (whole 64 KiB tiles, at most the largest piece a buffer is cut from)
/// of a heap of `kind` for `pool`, with no buffer in it; `None` where it is larger or no heap
/// has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, kind: Kind, pool: crate::hostmem::Pool, len: u64) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(STEP) || len > MOST {
        return None;
    }
    let kind = fixed_kind(kind, pool, len);
    let (heap, number, at) = take(device, kind, len)?;
    crate::hostmem::piece(pool, kind.place(), len);
    Some(Tiles { heap, number, at, len, kind, pool })
}

/// For the line of `crate::made`: buffers placed and given back since the
/// start, pieces lost, heaps held, heaps released since the start.
pub(crate) fn counts() -> [u64; 5] {
    let heaps = pools().iter().map(|p| p.heaps.iter().flatten().count() as u64).sum();
    [
        COUNT[0].load(Ordering::Relaxed),
        COUNT[1].load(Ordering::Relaxed),
        COUNT[2].load(Ordering::Relaxed),
        heaps,
        COUNT[3].load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod rx9060_fixed_tile_tests {
    use super::{
        FIXED_TILE_HEAP, HEAP, Kind, SMALL_CARD_LIMIT, SMALL_PC_HEAP, SMALL_UPLOAD_HEAP,
        SMALL_UPLOAD_LIMIT, card_heap_override, card_heap_size_for, pc_spare_idle,
        rx9060_fixed_tile_reusable, rx9060_fixed_tile_retire_indices, upload_heap_size_for,
    };

    #[test]
    fn pc_side_spares_expire_after_ten_idle_seconds() {
        assert!(!pc_spare_idle(None, 20_000));
        assert!(!pc_spare_idle(Some(10_000), 19_999));
        assert!(pc_spare_idle(Some(10_000), 20_000));
        assert!(pc_spare_idle(Some(1), 20_000));
    }

    #[test]
    fn system_memory_heaps_are_smaller_than_frame_and_card_heaps() {
        assert_eq!(Kind::ReadBack.heap_size(), SMALL_PC_HEAP);
        assert_eq!(Kind::Shared.heap_size(), SMALL_PC_HEAP);
        assert_eq!(upload_heap_size_for(8 << 30), SMALL_UPLOAD_HEAP);
        assert_eq!(upload_heap_size_for(16 << 30), HEAP);
        assert_eq!(upload_heap_size_for(SMALL_UPLOAD_LIMIT - 1), SMALL_UPLOAD_HEAP);
        assert_eq!(upload_heap_size_for(SMALL_UPLOAD_LIMIT), HEAP);
        assert_eq!(card_heap_size_for(12 << 30, None), SMALL_PC_HEAP);
        assert_eq!(card_heap_size_for(16 << 30, None), HEAP);
        assert_eq!(card_heap_size_for(SMALL_CARD_LIMIT - 1, None), SMALL_PC_HEAP);
        assert_eq!(card_heap_size_for(SMALL_CARD_LIMIT, None), HEAP);
        assert_eq!(card_heap_size_for(0, None), HEAP);
        assert_eq!(Kind::CardTilesFixed.heap_size(), FIXED_TILE_HEAP);
    }

    #[test]
    fn card_heap_override_accepts_only_supported_sizes() {
        assert_eq!(card_heap_override(Some("32")), Some(32 << 20));
        assert_eq!(card_heap_override(Some(" 64 ")), Some(64 << 20));
        assert_eq!(card_heap_override(Some("128")), Some(128 << 20));
        assert_eq!(card_heap_override(None), None);
        assert_eq!(card_heap_override(Some("48")), None);
    }

    #[test]
    fn card_heap_override_wins_over_automatic_adapter_sizing() {
        assert_eq!(card_heap_size_for(8 << 30, Some(128 << 20)), 128 << 20);
        assert_eq!(card_heap_size_for(16 << 30, Some(32 << 20)), 32 << 20);
    }

    #[test]
    fn fixed_tile_heap_is_not_reused_until_its_quarantine_elapses() {
        assert!(rx9060_fixed_tile_reusable(None, 0));
        assert!(!rx9060_fixed_tile_reusable(Some(100), 5_099));
        assert!(rx9060_fixed_tile_reusable(Some(100), 5_100));
        assert!(!rx9060_fixed_tile_reusable(Some(5_000), 9_999));
        assert!(rx9060_fixed_tile_reusable(Some(5_000), 10_000));
    }

    #[test]
    fn fixed_tile_trim_releases_oldest_spares_and_keeps_a_bounded_recent_reserve() {
        let idle = vec![(40, 4), (10, 1), (30, 3), (20, 2), (50, 5)];
        assert_eq!(rx9060_fixed_tile_retire_indices(idle.clone(), 2), [1, 2, 3]);
        assert_eq!(rx9060_fixed_tile_retire_indices(idle.clone(), 4), [1]);
        assert!(rx9060_fixed_tile_retire_indices(idle, 8).is_empty());
    }
}

#[cfg(test)]
mod upload_growth_tests {
    use super::{Kind, take_or_grow};

    #[test]
    fn upload_growth_does_not_gate_other_heap_kinds_or_uncoordinated_requests() {
        let result = take_or_grow(Kind::Upload, true, || None, || {
            // Simulate a driver callback while the upload heap is being created.
            assert_eq!(take_or_grow(Kind::Upload, true, || None, || Some(0)), None);
            assert_eq!(take_or_grow(Kind::Upload, false, || None, || Some(1)), Some(1));
            for kind in [Kind::ReadBack, Kind::Card, Kind::Shared, Kind::CardTilesFixed] {
                assert_eq!(take_or_grow(kind, true, || None, || Some(2)), Some(2));
            }
            Some(3)
        });
        assert_eq!(result, Some(3));
    }

    #[test]
    fn an_existing_upload_piece_does_not_wait_for_the_growth_gate() {
        let result = take_or_grow(Kind::Upload, true, || Some(Some(17)), || panic!("existing piece should win"));
        assert_eq!(result, Some(17));
    }

    #[test]
    fn a_refused_upload_pool_does_not_attempt_a_second_growth() {
        let result = take_or_grow(Kind::Upload, true, || Some(None), || panic!("refused pool must not grow"));
        assert_eq!(result, None::<usize>);
    }
}
