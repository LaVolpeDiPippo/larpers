//! Small GPU-owned buffer copies packed into bounded 16 MiB D3D12 heaps.
//!
//! The title's alias-pool copies keep their existing placement path. This
//! allocator is a fallback for small, zero-initialized owned copies: every
//! range is used once, so it never exposes stale bytes from an earlier copy.
//! Each Shadow keeps a reservation token until the resource is released.
//!
//! Heap retention is bounded by the maximum live placed-copy bytes, rather
//! than a fixed heap count; when long-lived copies pin too much heap space,
//! new copies fall back to committed resources until memory is released.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC,
    D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT,
    ID3D12Heap,
};

const HEAP: u64 = 16 << 20;
const LARGEST: u64 = 1 << 20;
const ALIGN: u64 = 1 << 16;
const SLACK: u64 = 64 << 20;

#[derive(Default)]
struct Counts {
    live: AtomicU64,
    kept: AtomicU64,
}
static COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

struct Book {
    counts: &'static Counts,
}
impl Drop for Book {
    fn drop(&mut self) {
        self.counts.kept.fetch_sub(HEAP, Relaxed);
    }
}

/// A placed copy's reservation; dropping it returns its byte accounting.
pub(crate) struct Placed {
    book: Arc<Book>,
    bytes: u64,
}
impl Drop for Placed {
    fn drop(&mut self) {
        self.book.counts.live.fetch_sub(self.bytes, Relaxed);
    }
}

fn fit(next: u64, size: u64) -> Option<(u64, u64)> {
    let at = next.checked_next_multiple_of(ALIGN)?;
    let end = at.checked_add(size.checked_next_multiple_of(ALIGN)?)?;
    (end <= HEAP).then_some((at, end))
}

fn may_grow(live: u64, kept: u64, size: u64) -> bool {
    kept.saturating_add(HEAP)
        <= live.saturating_add(size).saturating_mul(2).saturating_add(SLACK)
}

struct Now<H> {
    heap: H,
    next: u64,
    book: Arc<Book>,
}
struct Slabs<H> {
    counts: &'static Counts,
    now: Option<Now<H>>,
}

/// A new placement and any replaced heap. The latter is dropped by the caller
/// after releasing the allocator mutex, because a COM heap release can stall.
struct Placing<H> {
    placed: Option<(H, u64, Placed)>,
    gone: Option<H>,
}

impl<H: Clone> Slabs<H> {
    fn place_with_gone(&mut self, size: u64, make: impl FnOnce() -> Option<H>) -> Placing<H> {
        let mut out = Placing { placed: None, gone: None };
        if size == 0 || size > LARGEST {
            return out;
        }
        let bytes = size.next_multiple_of(ALIGN);
        let counts = self.counts;
        if let Some(now) = self.now.as_mut()
            && let Some((at, end)) = fit(now.next, bytes)
        {
            now.next = end;
            counts.live.fetch_add(bytes, Relaxed);
            out.placed = Some((now.heap.clone(), at, Placed { book: now.book.clone(), bytes }));
            return out;
        }

        // Previous ranges keep their heap through resource private data. Move
        // the cursor's last COM reference out so it can be released unlocked.
        out.gone = self.now.take().map(|now| now.heap);
        if !may_grow(counts.live.load(Relaxed), counts.kept.load(Relaxed), bytes) {
            return out;
        }
        let Some((at, end)) = fit(0, bytes) else { return out };
        let Some(heap) = make() else { return out };
        counts.kept.fetch_add(HEAP, Relaxed);
        let book = Arc::new(Book { counts });
        counts.live.fetch_add(bytes, Relaxed);
        let placed = Placed { book: book.clone(), bytes };
        self.now = Some(Now { heap: heap.clone(), next: end, book });
        out.placed = Some((heap, at, placed));
        out
    }

    #[cfg(test)]
    fn place(&mut self, size: u64, make: impl FnOnce() -> Option<H>) -> Option<(H, u64, Placed)> {
        self.place_with_gone(size, make).placed
    }
}
static SLABS: Mutex<Slabs<ID3D12Heap>> = Mutex::new(Slabs { counts: &COUNTS, now: None });

/// Whether small owned-copy heap placement is enabled (`LARP_COPY_SLAB`, default on).
/// Keep the opt-out available for driver A/B checks without changing the default path.
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::perf_flags::env_bool(&ON, "LARP_COPY_SLAB", "owned-copy slab heaps")
}

/// A fresh, never-previously-used range for a small owned buffer copy.
/// `None` lets the caller use a committed resource instead.
pub(crate) fn place(size: u64) -> Option<(ID3D12Heap, u64, Placed)> {
    if !enabled() {
        return None;
    }
    let placing = SLABS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .place_with_gone(size, make);
    // Release a replaced ID3D12Heap after unlocking SLABS.
    drop(placing.gone);
    placing.placed
}

fn make() -> Option<ID3D12Heap> {
    let host = crate::host::host()?;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation of a D3D12 heap for buffers.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(error = ?made.err(), "owned buffers: no shared heap could be made; falling back to committed resources (said once)");
        });
        return None;
    };
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    crate::host::name(&heap, || "small owned buffer copies".to_owned());
    tracing::debug!(
        live_mb = COUNTS.live.load(Relaxed) >> 20,
        kept_mb = (COUNTS.kept.load(Relaxed) + HEAP) >> 20,
        "owned buffers: a shared 16 MiB heap made"
    );
    Some(heap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts() -> &'static Counts {
        Box::leak(Box::default())
    }

    #[test]
    fn fit_uses_64_kib_alignment_and_never_overlaps() {
        assert_eq!(fit(0, 1), Some((0, ALIGN)));
        assert_eq!(fit(ALIGN, 3 * ALIGN), Some((ALIGN, 4 * ALIGN)));
        assert_eq!(fit(ALIGN + 1, ALIGN), Some((2 * ALIGN, 3 * ALIGN)));
    }

    #[test]
    fn fit_refuses_overflow_and_heap_overrun() {
        assert_eq!(fit(HEAP - ALIGN, ALIGN), Some((HEAP - ALIGN, HEAP)));
        assert_eq!(fit(HEAP - ALIGN, ALIGN + 1), None);
        assert_eq!(fit(HEAP, 1), None);
        assert_eq!(fit(u64::MAX - 1, ALIGN), None);
    }

    #[test]
    fn oversized_allocations_stay_committed() {
        let mut slabs = Slabs::<u32> { counts: counts(), now: None };
        assert!(slabs.place(0, || unreachable!()).is_none());
        assert!(slabs.place(LARGEST + 1, || unreachable!()).is_none());
    }

    #[test]
    fn placements_reuse_only_fresh_ranges_and_release_accounting() {
        let c = counts();
        let mut slabs = Slabs::<u32> { counts: c, now: None };
        let a = slabs.place(1, || Some(1)).unwrap();
        let b = slabs.place(ALIGN + 1, || unreachable!()).unwrap();
        assert_eq!((a.0, a.1, b.0, b.1), (1, 0, 1, ALIGN));
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (3 * ALIGN, HEAP));
        drop((a, b));
        assert_eq!(c.live.load(Relaxed), 0);
        // The current heap remains held by its active cursor until it rotates.
        assert_eq!(c.kept.load(Relaxed), HEAP);
        slabs.now = None;
        assert_eq!(c.kept.load(Relaxed), 0);
    }

    #[test]
    fn replaced_heap_is_returned_for_release_after_unlock() {
        // Use isolated counters: other allocator tests run concurrently and
        // may otherwise make the global growth budget legitimately refuse.
        static TEST_COUNTS: Counts = Counts {
            live: AtomicU64::new(0),
            kept: AtomicU64::new(0),
        };
        let c = &TEST_COUNTS;
        // The pre-existing heap is already included in retained-byte
        // accounting; dropping its Book must subtract this reservation.
        c.kept.store(HEAP, Relaxed);
        let old_book = Arc::new(Book { counts: c });
        let mut slabs = Slabs::<u32> {
            counts: c,
            now: Some(Now { heap: 7, next: HEAP, book: old_book }),
        };
        let placing = slabs.place_with_gone(ALIGN, || Some(9));
        assert_eq!(placing.gone, Some(7));
        let (heap, offset, _placed) = placing.placed.expect("fresh heap placement");
        assert_eq!((heap, offset), (9, 0));
        assert_eq!(slabs.now.as_ref().map(|now| now.heap), Some(9));
    }

    #[test]
    fn growth_is_bounded_by_live_placed_bytes_and_slack() {
        assert!(may_grow(0, 0, ALIGN));
        assert!(may_grow(0, HEAP, ALIGN));
        assert!(!may_grow(0, HEAP + SLACK + 1, ALIGN));
        assert!(may_grow(64 << 20, HEAP, ALIGN));
    }
}
