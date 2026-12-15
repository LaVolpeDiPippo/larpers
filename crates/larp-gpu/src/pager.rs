//! The layer's allocator of streamed memory, in place of the title's pager.
//!
//! **What it replaces.** The title's pager hands streamed resources
//! address ranges in two windows (A for the CPU, B for the GPU) and
//! maps pool pages under them with page-mapping calls on its own copy
//! queue. Here the windows are one
//! arena of ordinary title memory, write-watched like any plain reservation
//! (`crate::watch`), and nothing is mapped or unmapped in it: the
//! front end replaces the pager's entry points whole (`apps/larp`
//! `hooks::stream_pager`) and they call this module. `xmem_pager_init`
//! publishes the arena as both windows, so every address the title derives
//! from them (window B to A and back) is the arena address itself; the
//! title's own windows stay reserved and idle.
//!
//! **The arena.** A reservation of the window's size in the title's own
//! window's address range, made by the runtime as the title's plain
//! reservations are (`larp_hle` xmem `XMemVirtualAlloc`, registered in
//! `crate::regions`). Its pages are committed where the title's pager
//! mapped pool pages and decommitted where it unmapped them: a block's
//! first pages, as many as its chunk's size rounded to 64 KiB (the title
//! maps no more of a block), and a small page, at the hand-out; all of them
//! when the block or the emptied small page goes back to the free ones
//! (one a storage read still writes: when it leaves its rest). So what the
//! process has committed of the arena is what is handed out, and a title
//! or layer access to memory given back faults as it would on the console
//! once the unmap ran, where it read whatever the next owner wrote. The
//! layer's own reads of title memory at an address it holds from before a
//! release go through the kernel and fail there (`crate::safecopy`). Two
//! of its accesses come after the recording. The rectangle expansion
//! (`crate::draw`) reads its vertices at the submission: a streamed
//! buffer's only where a pipeline got no rectangle stage and its vertex
//! buffer is a piece (the pieces' line counts those reads). It reads a
//! piece's system copy with a copy that fails instead of faulting
//! (`crate::safecopy` `copy_known`): a page decommitted by then leaves the
//! rectangles zeroed and not drawn (counted in the pieces' line), and one
//! handed out again holds the next owner's bytes, as on the console. A
//! read-back's rows (`crate::host` `read_backs`) are written to the
//! address of the title's buffer object, which for a streamed buffer is
//! its piece's and no memory at all (`crate::pieces`).
//!
//! **The shapes.** As the title's pager hands them out:
//! - A chunk of over 61441 bytes gets a block of its own: 64 KiB pages, a
//!   power of two of them, aligned to the block's size, from a buddy
//!   allocator over the arena's pages ([`Buddy`]); the lowest free address
//!   that fits is taken.
//! - A smaller chunk gets 4 KiB slots in a small page (one 64 KiB page of 16
//!   slots); a chunk of the CPU (a resource map's virtual chunk) and one of
//!   the GPU (a physical chunk) never share a page. The first run of free
//!   slots that fits is taken, in the lowest page that has one.
//! - A map with a page count (`small_pages`, the trim of its last virtual
//!   chunk) gives back all of that chunk but its first slots: its page
//!   becomes a small page whose first `small_pages` slots stay handed out.
//!
//! **The budget.** The title's counter `g_mem_stream_pool_used` is kept as
//! the title's pager keeps it, under the title's own lock
//! (`g_xmem_pager_lock`, through the title's lock functions): a block adds
//! its chunk's size rounded to 64 KiB at the map's success, a new small
//! page adds 64 KiB, a small page emptied takes it back. A map whose
//! estimate does not fit under `g_mem_stream_pool_budget` is refused and
//! sets `g_mem_stream_starved`; a new small page is refused when the
//! counter stands at the budget. The peak is kept. This module keeps its
//! own count from what it holds, for the frame line beside the title's.
//!
//! **The GPU side.** Nothing of the arena is on the card: a buffer whose
//! memory lies in it has a piece of the layer's buffers (`crate::pieces`),
//! made from its bytes there and released when the memory comes back here
//! (a block, a small page's slots), and the ray-tracing structures named
//! in that memory end with it (`crate::rt::released`). Mip levels hold no
//! range of the arena: they are held under handles (`crate::mips`). A
//! loaded texture's bytes come with its chunk and go to the card under a
//! handle at the place; the pages that hold nothing else stay handed out
//! and committed, their content given up (`crate::streamed::placed`). Where
//! the title's pager would have unmapped pages of window B, the texture
//! events hear it (`crate::texevents::unmapped`).
//!
//! **Reads in flight.** The title's pager counts a block's users: a storage
//! read into a block holds it from its enqueue to its batch's poll, so a
//! block released meanwhile is not handed out again until the read is done.
//! Here a block or an emptied small page that a read the layer serves still
//! writes ([`install`]'s question, answered by the storage queue) rests
//! until it does not, and is looked at again before the next block is taken.
//! The title's count leaves at the release, as the title's does.
//!
//! **Checks.** A wrong hand-out corrupts memory silently. Every hand-out is
//! taken from free space only, so two live ones cannot overlap; every
//! release is checked against what is live there (a block of that shape, or
//! slots all handed out), and one that does not match is refused and said
//! loudly ([`breach`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// The pager's page and a small page's slot.
pub const PAGE: usize = 64 << 10;
const SLOT: usize = 4 << 10;
/// The smallest chunk that gets a block of its own (the title's
/// `xmem_pager_alloc_resource_map`: a chunk of 0 to 61441 bytes gets slots).
const BIG: u64 = 61442;
/// Orders of the buddy allocator: blocks of 1 to 2^MAX_ORDER pages.
const MAX_ORDER: usize = 20;

/// Where the title keeps what the allocator works with: offsets resolved to
/// addresses in its image.
#[derive(Clone, Copy, Debug)]
pub struct Title {
    /// `g_xmem_pager_lock` and the title's functions that take and give
    /// it (`fn(&lock)`).
    pub lock: usize,
    pub lock_fn: usize,
    pub unlock_fn: usize,
    /// `g_mem_stream_pool_used`, `g_mem_stream_pool_budget` (eight bytes
    /// each), `g_mem_stream_starved` (a byte) and the peak of the used
    /// count (eight bytes).
    pub used: usize,
    pub budget: usize,
    pub starved: usize,
    pub peak: usize,
    /// `g_mem_stream_category_budgets`: [`CATEGORIES`] budgets of eight
    /// bytes each.
    pub categories: usize,
}

/// The title's streaming categories, each with a budget of its own.
const CATEGORIES: usize = 10;

/// Where the title keeps the allocator's lock and counters ([`install`]).
static TITLE: OnceLock<Title> = OnceLock::new();
/// The pool budget the launch asked for, in bytes; 0 for the title's own
/// ([`install`], [`lower_budget`]).
static ASKED: AtomicU64 = AtomicU64::new(0);
/// Whether a storage read the layer serves, not finished, writes `[at, at +
/// len)` (`larp_hle` dstorage `destination_in_flight`).
static IN_FLIGHT: OnceLock<fn(usize, usize) -> bool> = OnceLock::new();
/// The arena's start and length, from [`open`].
static ARENA: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
/// The length of the reservation [`open`] was given, which the title is told as its windows'
/// size (the arena is its whole 64 KiB pages).
static RESERVED: AtomicUsize = AtomicUsize::new(0);

/// Whether any of `[at, at + len)` lies in the address range of streamed memory: the
/// reservation published as the pager's windows, `[base, base + its size)` as the title tests
/// an address against them (false before [`open`]). No buffer of `crate::rt` that holds
/// ray-tracing structures has a card range that meets it, so a structure's card address is
/// never a prebuilt structure's title address, nor an address the title would rebase as one
/// of its windows'.
pub(crate) fn meets_window(at: u64, len: u64) -> bool {
    // Acquire pairs with the Release stores in `open` and `clear_arena`.
    let size = RESERVED.load(std::sync::atomic::Ordering::Acquire) as u64;
    let base = ARENA[0].load(Relaxed) as u64;
    let Some(end) = base.checked_add(size) else {
        return false;
    };
    size != 0 && at < end && base < at.saturating_add(len.max(1))
}

/// Whether `[at, at + len)` lies in the committed-page arena.
pub(crate) fn in_arena(at: usize, len: usize) -> bool {
    let size = ARENA[1].load(std::sync::atomic::Ordering::Acquire);
    let base = ARENA[0].load(Relaxed);
    let Some(end) = base.checked_add(size) else {
        return false;
    };
    size != 0 && at >= base && at.checked_add(len).is_some_and(|range_end| range_end <= end)
}

/// The front end replaced the pager's entry points; `title` is where the
/// title keeps its lock and counters, `in_flight` whether a storage read
/// still writes a range, `budget` the pool budget the launch asked for in
/// place of the title's ([`lower_budget`]). Call before the title runs.
pub fn install(title: Title, in_flight: fn(usize, usize) -> bool, budget: Option<u64>) {
    let _ = TITLE.set(title);
    let _ = IN_FLIGHT.set(in_flight);
    ASKED.store(budget.unwrap_or(0), Relaxed);
}

/// The launch's streaming target lowers the title's texture and geometry
/// category budgets in proportion to the native pool, but preserves the
/// native total pool for required resources such as map, phone and save UI.
/// Lowering the total pool can leave required UI loads retrying forever even
/// after category fitting has already reduced optional detail.
///
/// Called from [`open`], after the title sets the native budget and before
/// the first hand-out.
/// Scales one category target relative to the title's native total pool.
/// The title counts these budgets in 64 KiB units.
#[inline]
fn scale_category_budget(category: u64, target: u64, native_pool: u64) -> u64 {
    if native_pool == 0 {
        return 0;
    }
    ((u128::from(category) * u128::from(target) / u128::from(native_pool)) as u64) & !0xFFFF
}

/// Reserves additional title-pool bytes without wrapping or exceeding its
/// native budget. Reused slots have a zero charge and therefore remain valid
/// even when the pool is exactly full.
#[inline]
fn reserve_within_budget(used: u64, charge: u64, budget: u64) -> Option<u64> {
    let next = used.checked_add(charge)?;
    (next <= budget).then_some(next)
}

/// Scales all ten category targets in the title's init window.
/// The native total pool is intentionally not changed.
unsafe fn scale_categories(t: &Title, asked: u64) -> Option<[[u64; 2]; CATEGORIES]> {
    // SAFETY: the title's pool budget, eight bytes in its mapped image.
    let own = unsafe { (t.budget as *const u64).read_volatile() };
    if asked == 0 || own == 0 || asked >= own {
        return None;
    }
    let mut categories = [[0u64; 2]; CATEGORIES];
    for (i, c) in categories.iter_mut().enumerate() {
        let at = (t.categories + i * 8) as *mut u64;
        // SAFETY: the title's ten budgets, eight bytes each, in its mapped
        // image; init is paused and no hand-out can race these writes.
        unsafe {
            c[0] = at.read_volatile();
            c[1] = scale_category_budget(c[0], asked, own);
            at.write_volatile(c[1]);
        }
    }
    Some(categories)
}

fn lower_budget() {
    let asked = ASKED.load(Relaxed) & !0xFFFF;
    if asked == 0 {
        return;
    }
    let t = title();
    // SAFETY: the title's pool budget, eight bytes in its mapped image.
    let own = unsafe { (t.budget as *const u64).read_volatile() };
    if own == 0 || asked >= own {
        tracing::warn!(
            asked_mb = asked >> 20,
            title_mb = own >> 20,
            "streamed memory: the category target is not below the native pool; category budgets stay unchanged"
        );
        return;
    }
    // SAFETY: called during pager init, before the first hand-out.
    let Some(categories) = (unsafe { scale_categories(t, asked) }) else { return };
    let mb = |i: usize| categories.iter().map(|c| format!("{:.1}", c[i] as f64 / 1048576.0)).collect::<Vec<_>>().join(", ");
    tracing::info!(
        "streamed memory: native total pool remains {} MB; category target {} MB (--stream-budget), category budgets from {} MB to {} MB",
        own >> 20,
        asked >> 20,
        mb(0),
        mb(1)
    );
}

/// Whole 64 KiB pages for a non-empty reservation that fits the allocator's `u32` page indices.
fn arena_pages(len: usize) -> Option<u32> {
    let pages = u32::try_from(len / PAGE).ok()?;
    (pages > 0).then_some(pages)
}

/// Clear the published bounds and allocator state when the reservation is invalid
/// or Windows could not reserve it.
fn clear_arena() {
    RESERVED.store(0, std::sync::atomic::Ordering::Release);
    ARENA[1].store(0, std::sync::atomic::Ordering::Release);
    ARENA[0].store(0, Relaxed);
    *state() = None;
}

/// The arena `[base, base + len)` was reserved (in place of `xmem_pager_init`):
/// hand-outs come from it from now on.
pub fn open(base: usize, len: usize) {
    let Some(pages) = base.checked_add(len).and_then(|_| arena_pages(len)) else {
        tracing::error!(
            base = format_args!("{base:#x}"),
            len = format_args!("{len:#x}"),
            "streamed memory: the pager arena is empty, exceeds the address space, or exceeds the page limit; it stays closed"
        );
        clear_arena();
        return;
    };
    let arena_len = (pages as usize).saturating_mul(PAGE);
    // Publish the base before either Release store: readers acquire one of the
    // sizes before trusting the corresponding base.
    ARENA[0].store(base, Relaxed);
    ARENA[1].store(arena_len, std::sync::atomic::Ordering::Release);
    RESERVED.store(len, std::sync::atomic::Ordering::Release);
    *state() = Some(State::new(base, pages));
    lower_budget();
    tracing::debug!(
        base = format_args!("{base:#x}"),
        len = format_args!("{arena_len:#x}"),
        "streamed memory: the layer's allocator serves the pager's hand-outs from this arena (both of the pager's \\
         windows)"
    );
    // A structure buffer made before the range was known may meet it (counted).
    crate::rt::window_opened(base as u64, len as u64);
}

/// The arena of `len` bytes could not be reserved: the pager's windows stay unset.
pub fn not_reserved(len: usize) {
    clear_arena();
    tracing::error!(
        len = format_args!("{len:#x}"),
        "streamed memory: the arena could not be reserved; the pager's windows stay unset"
    );
}

fn title() -> &'static Title {
    TITLE.get().expect("the allocator is installed before the title runs")
}

/// The title's lock, held while this lives.
struct Locked<'a>(&'a Title);

impl Locked<'static> {
    fn take() -> Self {
        let t = title();
        // SAFETY: the title's lock function on its lock, as its pager calls it.
        let lock: extern "system" fn(usize) = unsafe { std::mem::transmute(t.lock_fn) };
        lock(t.lock);
        Locked(t)
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: as above.
        let unlock: extern "system" fn(usize) = unsafe { std::mem::transmute(self.0.unlock_fn) };
        unlock(self.0.lock);
    }
}

impl Locked<'_> {
    fn used(&self) -> u64 {
        // SAFETY: the title's counter, eight bytes in its image; written
        // under the lock this holds.
        unsafe { (self.0.used as *const u64).read_volatile() }
    }
    fn set_used(&self, v: u64) {
        // SAFETY: as above.
        unsafe { (self.0.used as *mut u64).write_volatile(v) }
    }
    fn budget(&self) -> u64 {
        // SAFETY: as above.
        unsafe { (self.0.budget as *const u64).read_volatile() }
    }
    fn starve(&self) {
        // SAFETY: the title's flag, a byte in its image.
        unsafe { (self.0.starved as *mut u8).write_volatile(1) }
    }
    fn peak(&self) {
        let used = self.used();
        // SAFETY: the title's peak, eight bytes in its image.
        unsafe {
            let peak = self.0.peak as *mut u64;
            if peak.read_volatile() < used {
                peak.write_volatile(used);
            }
        }
    }
}

/// What a block was handed out for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// A resource map's virtual chunk: the CPU's.
    Cpu,
    /// A physical chunk: the GPU's.
    Gpu,
}

#[derive(Clone, Copy, Debug)]
struct Block {
    order: u8,
    kind: Kind,
    /// Its first pages that are committed: its chunk's.
    committed: u32,
}

/// A small page: whether it holds GPU chunks, and which of its 16 slots are
/// handed out.
#[derive(Clone, Copy, Debug)]
struct Small {
    gpu: bool,
    used: u16,
}

/// The longest run of free slots in a small page's bitmap: its start and
/// length.
fn longest_free(used: u16) -> (u32, u32) {
    let (mut best, mut at, mut run) = ((0, 0), 0, 0);
    for slot in 0..16 {
        if used >> slot & 1 == 0 {
            if run == 0 {
                at = slot;
            }
            run += 1;
            if run > best.1 {
                best = (at, run);
            }
        } else {
            run = 0;
        }
    }
    best
}

/// The first run of `n` free slots in a small page's bitmap.
fn first_fit(used: u16, n: u32) -> Option<u32> {
    let mask = ((1u32 << n) - 1) as u16;
    (0..=16 - n).find(|&slot| used & (mask << slot) == 0)
}

/// The buddy allocator over the arena's pages: free blocks by order, each
/// at a page aligned to its size.
struct Buddy {
    free: Vec<BTreeSet<u32>>,
}

impl Buddy {
    fn new(pages: u32) -> Buddy {
        let mut free = vec![BTreeSet::new(); MAX_ORDER + 1];
        let mut at = 0u32;
        while at < pages {
            let order = (0..=MAX_ORDER as u32)
                .rev()
                .find(|&k| at % (1 << k) == 0 && at as u64 + (1u64 << k) <= pages as u64)
                .unwrap_or(0);
            free[order as usize].insert(at);
            at += 1 << order;
        }
        Buddy { free }
    }

    /// A block of 2^`order` pages: the lowest free one that fits.
    fn take(&mut self, order: usize) -> Option<u32> {
        if order > MAX_ORDER {
            return None;
        }
        let (mut k, at) =
            (order..=MAX_ORDER).filter_map(|k| Some((k, *self.free[k].first()?))).min_by_key(|&(_, at)| at)?;
        self.free[k].remove(&at);
        while k > order {
            k -= 1;
            self.free[k].insert(at + (1 << k));
        }
        Some(at)
    }

    fn give(&mut self, mut at: u32, mut order: usize) {
        if order > MAX_ORDER {
            return;
        }
        while order < MAX_ORDER {
            let buddy = at ^ (1 << order);
            if !self.free[order].remove(&buddy) {
                break;
            }
            at = at.min(buddy);
            order += 1;
        }
        self.free[order].insert(at);
    }
}

/// The order of the block for `bytes`: the power of two of pages that holds
/// them (`MAX_ORDER + 1` when the request exceeds the buddy allocator's limit).
fn order_for(bytes: u64) -> usize {
    let pages = bytes.div_ceil(PAGE as u64).max(1);
    pages
        .checked_next_power_of_two()
        .map_or(MAX_ORDER + 1, |rounded| (rounded.trailing_zeros() as usize).min(MAX_ORDER + 1))
}

/// Rounds `bytes` up to 64 KiB, or returns `None` if that would overflow.
fn round64k_checked(bytes: u64) -> Option<u64> {
    bytes.checked_add(0xFFFF).map(|rounded| rounded & !0xFFFF)
}

/// Saturating fallback for diagnostics/refusal paths. Allocation paths should
/// validate with `round64k_checked` before using the result.
fn round64k(bytes: u64) -> u64 {
    round64k_checked(bytes).unwrap_or(!0xFFFF)
}

struct State {
    base: usize,
    pages: u32,
    buddy: Buddy,
    /// Live blocks by first page.
    blocks: BTreeMap<u32, Block>,
    /// Small pages by page, and per class (CPU 0, GPU 1) and longest free
    /// run (1 to 16) the pages that have it.
    small: BTreeMap<u32, Small>,
    runs: [[BTreeSet<u32>; 17]; 2],
    /// Blocks given back while a storage read still wrote them (first
    /// page, order and committed pages): free again once it does not
    /// ([`State::settle`]).
    resting: Vec<(u32, usize, u32)>,
    /// What is handed out, by the allocator's own count: blocks of chunks
    /// (their chunks' bytes rounded to 64 KiB), small pages (64 KiB each).
    counted: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    fn new(base: usize, pages: u32) -> State {
        State {
            base,
            pages,
            buddy: Buddy::new(pages),
            blocks: BTreeMap::new(),
            small: BTreeMap::new(),
            runs: std::array::from_fn(|_| std::array::from_fn(|_| BTreeSet::new())),
            resting: Vec::new(),
            counted: 0,
        }
    }

    fn address(&self, page: u32) -> usize {
        self.base.saturating_add((page as usize).saturating_mul(PAGE))
    }

    /// The arena page of `address`, if it lies in the arena and fits `u32`.
    fn page_of(&self, address: usize) -> Option<u32> {
        let off = address.checked_sub(self.base)?;
        let page = u32::try_from(off / PAGE).ok()?;
        (page < self.pages).then_some(page)
    }

    /// Whether a storage read still writes the block of 2^`order` pages at
    /// `page`. Invalid order arithmetic is treated as an unbounded range.
    fn written(&self, page: u32, order: usize) -> bool {
        let Some(f) = IN_FLIGHT.get() else { return false };
        let started = std::time::Instant::now();
        let at = self.address(page);
        let len = u32::try_from(order).ok()
            .and_then(|shift| PAGE.checked_shl(shift))
            .unwrap_or(usize::MAX);
        let written = f(at, len);
        add(IN_FLIGHT_ASKS, 1);
        add(IN_FLIGHT_NS, started.elapsed().as_nanos() as u64);
        written
    }

    /// A block nothing holds any more, its first `committed` pages
    /// committed, goes back to the free ones and its pages to the system,
    /// unless a storage read still writes it: then it rests as it is.
    fn give(&mut self, page: u32, order: usize, committed: u32) {
        if self.written(page, order) {
            self.resting.push((page, order, committed));
            add(RESTED, 1);
        } else {
            self.decommit(page, committed);
            self.buddy.give(page, order);
        }
    }

    /// The resting blocks whose reads are done go back to the free ones.
    fn settle(&mut self) {
        if self.resting.is_empty() {
            return;
        }
        let resting = std::mem::take(&mut self.resting);
        for (page, order, committed) in resting {
            if self.written(page, order) {
                self.resting.push((page, order, committed));
            } else {
                self.decommit(page, committed);
                self.buddy.give(page, order);
            }
        }
    }

    /// Commits `pages` pages from `page`, which a hand-out takes from the
    /// free ones (none of them committed); false if the host refused.
    fn commit(&self, page: u32, pages: u32) -> bool {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
        let _zone = larp_tracy::zone_fine!("streamed: arena pages committed");
        let started = std::time::Instant::now();
        let Some(len) = (pages as usize).checked_mul(PAGE).filter(|&len| len != 0) else {
            return false;
        };
        let Some(at) = (page as usize).checked_mul(PAGE).and_then(|offset| self.base.checked_add(offset)) else {
            return false;
        };
        // SAFETY: inside the arena's reservation, which is ours.
        let done = unsafe { VirtualAlloc(at as *const _, len, MEM_COMMIT, PAGE_READWRITE) };
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if done.is_null() {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "streamed memory: the host refused to commit pages of the arena; the hand-out is refused"
            );
            return false;
        }
        add(COMMITS, 1);
        COMMITTED.fetch_add(len as u64, Relaxed);
        true
    }

    /// The `pages` committed pages from `page`, of a block that goes back
    /// to the free ones, go back to the system. Refused (said): they stay
    /// committed and counted, a later hand-out's commit finds them so, and
    /// the count of committed bytes runs high by them from then on.
    fn decommit(&self, page: u32, pages: u32) {
        use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
        let _zone = larp_tracy::zone_fine!("streamed: arena pages decommitted");
        let started = std::time::Instant::now();
        let Some(len) = (pages as usize).checked_mul(PAGE).filter(|&len| len != 0) else {
            return;
        };
        let Some(at) = (page as usize).checked_mul(PAGE).and_then(|offset| self.base.checked_add(offset)) else {
            return;
        };
        // SAFETY: pages of the arena's reservation that nothing is handed
        // out in and no storage read writes (`give`, `settle`).
        let done = unsafe { VirtualFree(at as *mut _, len, MEM_DECOMMIT) } != 0;
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if !done {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "streamed memory: the host refused to decommit pages of the arena; they stay committed"
            );
            return;
        }
        add(DECOMMITS, 1);
        COMMITTED.fetch_sub(len as u64, Relaxed);
    }

    /// A block that holds `bytes`, handed out as `kind`: it counts `bytes`
    /// (a multiple of 64 KiB).
    fn block(&mut self, bytes: u64, kind: Kind) -> Option<usize> {
        if bytes == 0 {
            refuse(REFUSED_ROOM, 0);
            return None;
        }
        let order = order_for(bytes);
        let Some(rounded) = round64k_checked(bytes) else {
            refuse(REFUSED_ROOM, round64k(bytes));
            return None;
        };
        if order > MAX_ORDER {
            refuse(REFUSED_ROOM, rounded);
            return None;
        }
        self.settle();
        let Some(page) = self.buddy.take(order) else {
            refuse(REFUSED_ROOM, rounded);
            return None;
        };
        let Some(committed) = u32::try_from(rounded / PAGE as u64).ok() else {
            self.buddy.give(page, order);
            refuse(REFUSED_ROOM, rounded);
            return None;
        };
        if !self.commit(page, committed) {
            self.buddy.give(page, order);
            refuse(REFUSED_ROOM, rounded);
            return None;
        }
        self.blocks.insert(page, Block { order: order as u8, kind, committed });
        self.counted = self.counted.saturating_add(rounded);
        Some(self.address(page))
    }

    /// Gives back the block at `address` that was handed out as `kind` for
    /// `bytes`: its bytes counted, or None (said) if no such block is live.
    fn unblock(&mut self, address: usize, bytes: u64, kind: Kind, what: &str) -> Option<Block> {
        let page = self.page_of(address).filter(|&p| self.address(p) == address);
        let Some((page, b)) = page.and_then(|p| Some((p, *self.blocks.get(&p)?))) else {
            breach(format_args!("{what}: {address:#x}+{bytes:#x} is no block handed out; nothing is given back"));
            return None;
        };
        if b.kind != kind
            || round64k_checked(bytes).is_none_or(|rounded| {
                rounded == 0 || ((PAGE as u64) << b.order) < rounded
            })
        {
            breach(format_args!(
                "{what}: {address:#x}+{bytes:#x} does not match the block handed out there ({:?}, {:#x} bytes); \\
                 nothing is given back",
                b.kind,
                PAGE << b.order
            ));
            return None;
        }
        // Invalidate deferred piece reads and RT structures before this block
        // is published to the buddy allocator and can be handed to another owner.
        crate::pieces::released(address, PAGE << b.order);
        crate::rt::released(address, PAGE << b.order);
        self.blocks.remove(&page);
        self.give(page, b.order as usize, b.committed);
        let committed_bytes = u64::from(b.committed).saturating_mul(PAGE as u64);
        self.counted = self.counted.saturating_sub(committed_bytes);
        Some(b)
    }

    fn index(&mut self, page: u32, s: Small, on: bool) {
        let run = if s.used == u16::MAX { 0 } else { longest_free(s.used).1 } as usize;
        if run == 0 {
            return;
        }
        let set = &mut self.runs[usize::from(s.gpu)][run];
        if on {
            set.insert(page);
        } else {
            set.remove(&page);
        }
    }

    fn set_small(&mut self, page: u32, s: Small) {
        if let Some(old) = self.small.insert(page, s) {
            self.index(page, old, false);
        }
        self.index(page, s, true);
    }

    /// `n` slots (1 to 16) in a small page of the class, from an existing
    /// page if one has them; a new page adds 64 KiB to the title's count,
    /// unless it stands at the budget.
    fn slots(&mut self, t: &Locked<'_>, n: u32, gpu: bool) -> Option<usize> {
        if n <= 15 {
            let found = (n as usize..=16)
                .filter_map(|run| self.runs[usize::from(gpu)][run].first().copied())
                .min();
            if let Some(page) = found {
                let mut s = self.small[&page];
                let slot = first_fit(s.used, n).expect("a page indexed by its longest free run has it");
                s.used |= (((1u32 << n) - 1) as u16) << slot;
                self.set_small(page, s);
                return Some(self.address(page) + slot as usize * SLOT);
            }
        }
        let Some(after_page) = reserve_within_budget(t.used(), PAGE as u64, t.budget()) else {
            t.starve();
            refuse(REFUSED_BUDGET, PAGE as u64);
            return None;
        };
        self.settle();
        let Some(page) = self.buddy.take(0) else {
            refuse(REFUSED_ROOM, u64::from(n) * SLOT as u64);
            return None;
        };
        if !self.commit(page, 1) {
            self.buddy.give(page, 0);
            refuse(REFUSED_ROOM, u64::from(n) * SLOT as u64);
            return None;
        }
        t.set_used(after_page);
        self.counted = self.counted.saturating_add(PAGE as u64);
        self.set_small(page, Small { gpu, used: ((1u32 << n) - 1) as u16 });
        add(SMALL_PAGES, 1);
        Some(self.address(page))
    }

    /// Gives back `n` slots from `address` (the title's
    /// `xmem_pager_free_small`): a page handed out as a one-page block
    /// becomes a small page first, all of its slots handed out; a small page
    /// emptied goes back, and takes 64 KiB from the title's count.
    fn unslot(&mut self, t: &Locked<'_>, address: usize, n: u32, what: &str) {
        let Some(page) = self.page_of(address) else {
            breach(format_args!("{what}: {address:#x} is outside the arena; nothing is given back"));
            return;
        };
        let slot = address
            .checked_sub(self.address(page))
            .and_then(|offset| u32::try_from(offset / SLOT).ok());
        if n == 0
            || address % SLOT != 0
            || slot.is_none_or(|slot| slot.checked_add(n).is_none_or(|end| end > 16))
        {
            breach(format_args!(
                "{what}: {n} slots from {address:#x} do not lie in one small page; nothing is given back"
            ));
            return;
        }
        let slot = slot.expect("slot bounds were checked above");
        if !self.small.contains_key(&page) {
            match self.blocks.get(&page) {
                Some(b) if b.order == 0 => {
                    let gpu = b.kind == Kind::Gpu;
                    self.blocks.remove(&page);
                    // Its 64 KiB stay counted, as the small page's.
                    self.set_small(page, Small { gpu, used: u16::MAX });
                    add(MADE_SMALL, 1);
                }
                _ => {
                    breach(format_args!(
                        "{what}: {n} slots from {address:#x}, a page that is no small page; nothing is given back"
                    ));
                    return;
                }
            }
        }
        let mut s = self.small[&page];
        let mask = (((1u32 << n) - 1) as u16) << slot;
        if s.used & mask != mask {
            breach(format_args!(
                "{what}: {n} slots from {address:#x}, of which some were not handed out (page {:#06x}); nothing is \
                 given back",
                s.used
            ));
            return;
        }
        // Invalidate the old piece identity before publishing the slots as free.
        crate::pieces::released(address, n as usize * SLOT);
        crate::rt::released(address, n as usize * SLOT);
        s.used &= !mask;
        if s.used != 0 {
            self.set_small(page, s);
            return;
        }
        self.index(page, self.small[&page], false);
        self.small.remove(&page);
        self.give(page, 0, 1);
        t.set_used(t.used().saturating_sub(PAGE as u64));
        self.counted = self.counted.saturating_sub(PAGE as u64);
        add(SMALL_EMPTIED, 1);
        // The title's pager unmaps it for both processors.
        let at = self.address(page);
        crate::texevents::unmapped(at, PAGE);
    }
}

/// Consecutive streamed-map refusals on one title thread. The title retries
/// some allocations while the native pool is full; after a short burst we
/// yield the core to threads that can release memory instead of burning a
/// full Windows timer tick or spinning continuously.
const REFUSAL_YIELD_THRESHOLD: u32 = 8;

thread_local! {
    static REFUSAL_STREAK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn next_refusal_streak(streak: u32) -> (u32, bool) {
    let next = streak.saturating_add(1);
    (next, next > REFUSAL_YIELD_THRESHOLD)
}

fn backoff_refusal() {
    let yield_core = REFUSAL_STREAK.with(|streak| {
        let (next, yield_core) = next_refusal_streak(streak.get());
        streak.set(next);
        yield_core
    });
    if yield_core {
        std::thread::yield_now();
    }
}

fn reset_refusal_streak() {
    REFUSAL_STREAK.with(|streak| streak.set(0));
}

#[cfg(test)]
mod refusal_yield_tests {
    use super::{REFUSAL_YIELD_THRESHOLD, next_refusal_streak};

    #[test]
    fn yields_only_after_a_short_consecutive_refusal_burst() {
        let mut streak = 0;
        for _ in 0..REFUSAL_YIELD_THRESHOLD {
            let (next, should_yield) = next_refusal_streak(streak);
            streak = next;
            assert!(!should_yield);
        }
        let (next, should_yield) = next_refusal_streak(streak);
        assert!(should_yield);
        assert_eq!(next, REFUSAL_YIELD_THRESHOLD + 1);
        assert_eq!(next_refusal_streak(0), (1, false));
    }

    #[test]
    fn refusal_streak_saturates_instead_of_wrapping() {
        assert_eq!(next_refusal_streak(u32::MAX), (u32::MAX, true));
    }
}

/// A chunk of a resource map, 24 bytes from +16: `{source, destination,
/// size}`; the virtual chunks first.
///
/// # Safety
/// `map` is a live resource map with at least `i + 1` chunks.
unsafe fn chunk(map: *mut u8, i: usize) -> *mut u64 {
    // SAFETY: by the contract.
    unsafe { map.add(16 + 24 * i).cast::<u64>() }
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map)`: every chunk of
/// the map gets its memory (the destination of each written in the map,
/// the map's base the first chunk's), or none does. True if they did.
///
/// # Safety
/// `map` is the title's resource map (`virtual_count` at +0,
/// `physical_count` at +1, the base at +8, the chunks from +16), alive and
/// the caller's for the call.
pub unsafe fn alloc_map(map: *mut u8) -> bool {
    REFUSAL_DURING_MAP.set(false);
    let handed = {
        let t = Locked::take();
        let mut g = state();
        let Some(st) = g.as_mut() else {
            breach(format_args!("a resource map's hand-out before the arena was opened; it is refused"));
            return false;
        };
        // SAFETY: the caller's live resource map, with the title lock and allocator state held.
        unsafe { alloc_map_locked(&t, st, map) }
    };
    // Both the title's pager lock and our allocator lock are released before
    // yielding: a freeing thread must be able to make progress while this
    // caller retries a full/fragmented pool.
    if handed {
        take_map_refusal();
        reset_refusal_streak();
    } else if take_map_refusal() {
        backoff_refusal();
    } else {
        // Invalid maps and pre-init calls are not memory-pressure retries.
        reset_refusal_streak();
    }
    handed
}

/// Allocates one resource map with the title lock and allocator state already held.
///
/// # Safety
/// `map` is the title's live resource-map object and remains valid for this call.
unsafe fn alloc_map_locked(t: &Locked<'_>, st: &mut State, map: *mut u8) -> bool {
    // SAFETY: the map's header and chunks, by the contract.
    let (virtuals, physicals) = unsafe { (usize::from(map.read()), usize::from(map.add(1).read())) };
    let Some(count) = virtuals.checked_add(physicals) else {
        breach(format_args!("a resource map has an overflowing chunk count; it is refused"));
        return false;
    };
    // SAFETY: as above.
    let size = |i: usize| unsafe { chunk(map, i).add(2).read_unaligned() };
    let sizes: Vec<u64> = (0..count).map(&size).collect();

    // Reserve only large blocks up front. Small chunks may reuse already
    // committed page slots; charging them as if every chunk needed a new
    // page can refuse UI maps even when the arena has reusable slots.
    let mut blocks = 0u64;
    for &bytes in &sizes {
        if bytes >= BIG {
            let Some(rounded) = round64k_checked(bytes) else {
                breach(format_args!("a resource map chunk size overflows; it is refused"));
                return false;
            };
            let Some(total) = blocks.checked_add(rounded) else {
                breach(format_args!("a resource map's block estimate overflows; it is refused"));
                return false;
            };
            blocks = total;
        }
    }
    let Some(reserved) = reserve_within_budget(t.used(), blocks, t.budget()) else {
        t.starve();
        refuse(REFUSED_BUDGET, blocks);
        return false;
    };
    // Hold the block reservation while small chunks reuse pages or charge
    // only the genuinely new pages they need.
    t.set_used(reserved);

    let mut done = 0;
    for (i, &bytes) in sizes.iter().enumerate() {
        let gpu = i >= virtuals;
        let at = if bytes < BIG {
            st.slots(t, slots_for(bytes), gpu)
        } else {
            st.block(round64k(bytes), if gpu { Kind::Gpu } else { Kind::Cpu })
        };
        let Some(at) = at else { break };
        // SAFETY: as above.
        unsafe { chunk(map, i).add(1).write_unaligned(at as u64) };
        done += 1;
    }
    if done < count {
        // Return completed hand-outs in reverse order. New small pages release
        // their own charge; large blocks are returned by releasing their arena
        // allocation, then the upfront block reservation is removed once.
        for (i, &bytes) in sizes.iter().enumerate().take(done).rev() {
            // SAFETY: as above.
            let at = unsafe { chunk(map, i).add(1).read_unaligned() } as usize;
            if bytes < BIG {
                st.unslot(t, at, slots_for(bytes), "a refused map's hand-out back");
            } else {
                let kind = if i >= virtuals { Kind::Gpu } else { Kind::Cpu };
                let _ = st.unblock(at, round64k(bytes), kind, "a refused map's hand-out back");
            }
        }
        t.set_used(t.used().saturating_sub(blocks));
        add(REFUSED_MAPS, 1);
        return false;
    }

    for (i, &bytes) in sizes.iter().enumerate() {
        let gpu = i >= virtuals;
        if bytes >= BIG {
            add(if gpu { BLOCKS_GPU } else { BLOCKS_CPU }, 1);
        } else {
            add(if gpu { SLOTS_GPU } else { SLOTS_CPU }, 1);
        }
    }
    t.peak();
    // SAFETY: as above; the title's map takes its first chunk's address as
    // its base (whatever +24 holds when the map is empty).
    unsafe { map.add(8).cast::<u64>().write_unaligned(map.add(24).cast::<u64>().read_unaligned()) };
    true
}
/// The slots of a small chunk of `size` bytes; a chunk of no bytes takes
/// one, so that its address is its own.
fn slots_for(size: u64) -> u32 {
    size.checked_add(4095)
        .map_or(16, |rounded| (rounded >> 12).clamp(1, 16) as u32)
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`: the map's chunks
/// go back, but with a page count at +2 (`small_pages`) the last virtual
/// chunk keeps its first `small_pages` slots (as a small page), and the
/// title's loop then walks one chunk fewer from the first.
///
/// # Safety
/// As [`alloc_map`].
pub unsafe fn free_map(map: *mut u8) {
    let t = Locked::take();
    // SAFETY: the map's header, by the contract.
    let (mut virtuals, physicals, kept) =
        unsafe { (usize::from(map.read()), usize::from(map.add(1).read()), map.add(2).cast::<u16>().read_unaligned()) };
    // SAFETY: the map's chunks.
    let field = |i: usize, f: usize| unsafe { chunk(map, i).add(f).read_unaligned() };
    let mut g = state();
    let Some(st) = g.as_mut() else {
        breach(format_args!("a resource map's release before the arena was opened; nothing is given back"));
        return;
    };
    // The first physical chunk, as the header says.
    let first_physical = virtuals;
    if kept != 0 && virtuals != 0 {
        let i = virtuals - 1;
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        trim(st, &t, at, size, kept);
        virtuals -= 1;
    } else if kept != 0 {
        breach(format_args!("a map with a page count and no virtual chunk; the count is not read"));
    }
    if kept != 0 && physicals != 0 {
        breach(format_args!(
            "a map with a page count and {physicals} physical chunks: the title's release walks its chunks from the \
             first to one before the last, as here"
        ));
    }
    // Count after the optional trim: that final virtual chunk is already
    // partially released and must not be handed back a second time.
    let Some(count) = virtuals.checked_add(physicals) else {
        breach(format_args!("a resource map release has an overflowing chunk count; nothing is given back"));
        return;
    };
    for i in 0..count {
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        let gpu = i >= first_physical;
        if size < BIG {
            st.unslot(&t, at, slots_for(size), "a map's small chunk");
            add(if gpu { FREED_SLOTS_GPU } else { FREED_SLOTS_CPU }, 1);
            continue;
        }
        let Some(bytes) = round64k_checked(size) else {
            breach(format_args!("a map's chunk {at:#x}+{size:#x} has an overflowing size; nothing is given back"));
            continue;
        };
        if st.unblock(at, bytes, if gpu { Kind::Gpu } else { Kind::Cpu }, "a map's chunk").is_none() {
            continue;
        }
        t.set_used(t.used().saturating_sub(bytes));
        add(if gpu { FREED_GPU } else { FREED_CPU }, 1);
        if gpu {
            crate::texevents::unmapped(at, bytes as usize);
        }
    }
}

/// The trim of the chunk at `at`, `size` bytes, to its first `kept` slots
/// (the title's release of a map with a page count): the 64 KiB pages past
/// the kept slots' go back (and leave the title's count), and the kept
/// slots' last page becomes a small page whose slots past them go back.
fn trim(st: &mut State, t: &Locked<'_>, at: usize, size: u64, kept: u16) {
    add(TRIMS, 1);
    let keep = (u64::from(kept) << 12).wrapping_add(0xFFFF) & 0x1FFF_0000;
    let gone = size.checked_add(4095).map(|rounded| rounded & !0xFFFF).and_then(|rounded| rounded.checked_sub(keep));
    if size >= BIG {
        let Some(page) = st.page_of(at).filter(|&p| st.address(p) == at) else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return;
        };
        let Some(b) = st.blocks.get(&page).copied() else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return;
        };
        if b.order != 0 || gone != Some(0) {
            // The title's trim writer trims chunks of at most 64 KiB, which
            // are one page.
            breach(format_args!(
                "a trim of {at:#x}+{size:#x} to {kept} slots, a block of {} pages: not a shape the title makes; the \
                 chunk is kept whole",
                1u32 << b.order
            ));
            return;
        }
        if kept & 0xF != 0 {
            let Some(trim_at) = at.checked_add(usize::from(kept) << 12) else {
                breach(format_args!("a trim address overflows; the kept slots are not changed"));
                return;
            };
            st.unslot(t, trim_at, 16 - u32::from(kept & 0xF), "a trim");
        }
        return;
    }
    // A chunk of slots: the slots past the kept ones go back. Under 61441
    // bytes the title's own arithmetic would also give back a range of
    // pages that is not there (its 64 KiB rounding of the size is 0 and of
    // the kept slots is not).
    if gone != Some(0) {
        breach(format_args!(
            "a trim of the small chunk {at:#x}+{size:#x} to {kept} slots, which the title's release would mishandle; \
             its slots past those go back"
        ));
    }
    let n = slots_for(size);
    if u32::from(kept) < n {
        let Some(trim_at) = at.checked_add(usize::from(kept) << 12) else {
            breach(format_args!("a small-trim address overflows; its kept slots are not changed"));
            return;
        };
        st.unslot(t, trim_at, n - u32::from(kept), "a trim of a small chunk");
    }
}

/// Something the allocator was asked that does not match what it holds:
/// said loudly (the first [`SAID`] of them), counted for the report.
fn breach(what: std::fmt::Arguments) {
    const SAID: u64 = 64;
    let n = BREACHES.fetch_add(1, Relaxed);
    if n < SAID {
        tracing::error!("streamed memory: {what} (an invariant of the allocator broken; {} so far)", n + 1);
    } else if n == SAID {
        tracing::error!("streamed memory: further broken invariants are counted in the report only");
    }
}

// Per-frame counts.
const BLOCKS_CPU: usize = 0;
const BLOCKS_GPU: usize = 1;
const SLOTS_CPU: usize = 2;
const SLOTS_GPU: usize = 3;
const FREED_CPU: usize = 5;
const FREED_GPU: usize = 6;
const FREED_SLOTS_CPU: usize = 7;
const FREED_SLOTS_GPU: usize = 8;
const SMALL_PAGES: usize = 10;
const SMALL_EMPTIED: usize = 11;
const MADE_SMALL: usize = 12;
const TRIMS: usize = 13;
const REFUSED_BUDGET: usize = 14;
const REFUSED_MAPS: usize = 15;
const REFUSED_ROOM: usize = 16;
const RESTED: usize = 21;
const COMMITS: usize = 22;
const DECOMMITS: usize = 23;
/// Nanoseconds in the system's commits and decommits.
const SYSTEM_NS: usize = 24;
/// Asks whether a storage read writes a block ([`State::written`]), and
/// the nanoseconds in them.
const IN_FLIGHT_ASKS: usize = 25;
const IN_FLIGHT_NS: usize = 26;
const REFUSED_BUDGET_BYTES: usize = 27;
const REFUSED_ROOM_BYTES: usize = 28;
const COUNTS: usize = 29;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static BREACHES: AtomicU64 = AtomicU64::new(0);
/// Bytes of the arena committed now.
static COMMITTED: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, n: u64) {
    FRAME[i].fetch_add(n, Relaxed);
}

/// Counts one rejected allocation and the bytes it requested.
thread_local! {
    static REFUSAL_DURING_MAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn refuse(kind: usize, bytes: u64) {
    REFUSAL_DURING_MAP.set(true);
    add(kind, 1);
    add(
        if kind == REFUSED_BUDGET { REFUSED_BUDGET_BYTES } else { REFUSED_ROOM_BYTES },
        bytes,
    );
}

fn take_map_refusal() -> bool {
    REFUSAL_DURING_MAP.replace(false)
}

const REFUSALS_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Refused {
    budget: u64,
    budget_bytes: u64,
    room: u64,
    room_bytes: u64,
}

struct Refusals {
    said: Option<std::time::Instant>,
    sum: Refused,
}

impl Refusals {
    const fn new() -> Self {
        Self {
            said: None,
            sum: Refused { budget: 0, budget_bytes: 0, room: 0, room_bytes: 0 },
        }
    }

    fn note(
        &mut self,
        now: std::time::Instant,
        r: Refused,
    ) -> Option<(Refused, Option<std::time::Duration>)> {
        self.sum.budget = self.sum.budget.saturating_add(r.budget);
        self.sum.budget_bytes = self.sum.budget_bytes.saturating_add(r.budget_bytes);
        self.sum.room = self.sum.room.saturating_add(r.room);
        self.sum.room_bytes = self.sum.room_bytes.saturating_add(r.room_bytes);
        if self.sum.budget == 0 && self.sum.room == 0 {
            return None;
        }
        let since = self.said.map(|at| now.saturating_duration_since(at));
        if since.is_some_and(|elapsed| elapsed < REFUSALS_EVERY) {
            return None;
        }
        self.said = Some(now);
        Some((std::mem::take(&mut self.sum), since))
    }

    fn held(&self) -> bool {
        self.sum != Refused::default()
    }
}

fn must_note(r: Refused, held: bool) -> bool {
    held || r != Refused::default()
}

static REFUSALS: Mutex<Refusals> = Mutex::new(Refusals::new());
static REFUSALS_HELD: AtomicBool = AtomicBool::new(false);

/// A launch budget that refuses this many streamed allocations in one
/// report period is likely holding the pool below the title's own budget.
const STARVED_REFUSALS: u64 = 10_000;

/// Only warn when a budget was explicitly supplied at launch. The title's
/// automatic/default budget must not produce an actionable "raise it" warning.
fn starved_by_native_budget(refused: Refused) -> bool {
    refused.budget >= STARVED_REFUSALS
}

fn starved_line(
    refused: Refused,
    since: Option<std::time::Duration>,
    used: u64,
    budget: u64,
) -> String {
    let mb = |bytes: u64| bytes as f64 / (1 << 20) as f64;
    let elapsed = since.map_or_else(
        || "since the start".to_owned(),
        |duration| format!("in the last {} s", duration.as_secs()),
    );
    format!(
        "streamed memory: sustained pressure on the native total pool: {} loads were refused {elapsed} \\
         (in use {:.1} MB of {:.1} MB). stream_budget only scales texture and geometry categories; it \\
         does not cap this total pool. Check system commit headroom and competing memory use",
        refused.budget,
        mb(used),
        mb(budget),
    )
}

/// Whether the single actionable starvation warning has already been said.
static STARVED_SAID: AtomicBool = AtomicBool::new(false);

fn title_use() -> (u64, u64) {
    let title = title();
    // SAFETY: the title's counters are aligned u64 values in its mapped image.
    unsafe {
        (
            (title.used as *const u64).read_volatile(),
            (title.budget as *const u64).read_volatile(),
        )
    }
}

fn refusal_line(
    refused: Refused,
    since: Option<std::time::Duration>,
    used: u64,
    budget: u64,
) -> String {
    let mb = |bytes: u64| bytes as f64 / (1 << 20) as f64;
    let elapsed = since.map_or_else(
        || "since the start".to_owned(),
        |duration| format!("in the last {} s", duration.as_secs()),
    );
    let budget_label = if refused.budget == 1 { "refusal" } else { "refusals" };
    format!(
        "streamed memory: {} {budget_label} of {:.1} MB for the title's budget and {} of {:.1} MB for room in the arena {elapsed} (in use {:.1} MB of a {:.1} MB budget); while refused, the title may show lower-detail or missing streamed models and textures",
        refused.budget,
        mb(refused.budget_bytes),
        refused.room,
        mb(refused.room_bytes),
        mb(used),
        mb(budget),
    )
}

/// The allocator's frame line, in every build, beside the line of changes
/// of title memory's mapping (`crate::host`).
pub(crate) fn line(frames: f64) {
    if ARENA[1].load(Relaxed) == 0 {
        return;
    }
    let n: [u64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed));
    let c: [f64; COUNTS] = n.map(|count| count as f64 / frames);
    let refused = Refused {
        budget: n[REFUSED_BUDGET],
        budget_bytes: n[REFUSED_BUDGET_BYTES],
        room: n[REFUSED_ROOM],
        room_bytes: n[REFUSED_ROOM_BYTES],
    };
    let said = if must_note(refused, REFUSALS_HELD.load(Relaxed)) {
        let mut state = REFUSALS.lock().unwrap_or_else(|e| e.into_inner());
        let said = state.note(std::time::Instant::now(), refused);
        REFUSALS_HELD.store(state.held(), Relaxed);
        said
    } else {
        None
    };
    if let Some((refused, since)) = said {
        let (used, budget) = title_use();
        tracing::info!("{}", refusal_line(refused, since, used, budget));
        if starved_by_native_budget(refused) && !STARVED_SAID.swap(true, Relaxed) {
            tracing::warn!("{}", starved_line(refused, since, used, budget));
        }
    }
    // The registry walk and allocator lock below are only for the debug
    // line. Do not stop a title present or streaming worker for a hidden line.
    if !tracing::enabled!(tracing::Level::DEBUG) { return; }
    let (counted, resting) = state().as_ref().map_or((0, 0), |s| (s.counted, s.resting.len()));
    let t = title();
    // SAFETY: the title's counters, eight bytes each in its image; read
    // without its lock, for the log.
    let (used, budget) =
        unsafe { ((t.used as *const u64).read_volatile(), (t.budget as *const u64).read_volatile()) };
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    let (textures, texture_bytes, texture_pages) =
        crate::texevents::placed_in(ARENA[0].load(Relaxed) as u64, ARENA[1].load(Relaxed) as u64);
    tracing::debug!(
        "streamed memory per frame (the layer's allocator): handed out {:.1} CPU blocks, {:.1} GPU blocks, {:.1} CPU \
         slot runs, {:.1} GPU slot runs ({:.1} new small pages); given back {:.1} CPU blocks, {:.1} GPU blocks, \
         {:.1} CPU slot runs, {:.1} GPU slot runs ({:.1} small pages emptied, {:.2} trims, {:.2} blocks made small \
         pages); refused {:.2} for the budget, {:.2} maps undone, {:.2} for room in the arena; blocks given back \
         under a read {:.2} (resting now {}); now in use {:.1} MB by its count, {:.1} MB by the title's \
         (g_mem_stream_pool_used, budget {:.1} MB), arena committed {:.1} MB ({:.1} commits and {:.1} decommits a \
         frame, {:.3} ms in them); {:.1} asks whether a storage read writes a block, {:.3} ms in them; \
         textures placed in it now {} of \
         {:.1} MB, {:.1} MB of that on pages that hold nothing else; loaded textures' pages given up to the system \
         since the start {:.1} MB; broken invariants since the start {}",
        c[BLOCKS_CPU],
        c[BLOCKS_GPU],
        c[SLOTS_CPU],
        c[SLOTS_GPU],
        c[SMALL_PAGES],
        c[FREED_CPU],
        c[FREED_GPU],
        c[FREED_SLOTS_CPU],
        c[FREED_SLOTS_GPU],
        c[SMALL_EMPTIED],
        c[TRIMS],
        c[MADE_SMALL],
        c[REFUSED_BUDGET],
        c[REFUSED_MAPS],
        c[REFUSED_ROOM],
        c[RESTED],
        resting,
        mb(counted),
        mb(used),
        mb(budget),
        mb(COMMITTED.load(Relaxed)),
        c[COMMITS],
        c[DECOMMITS],
        c[SYSTEM_NS] / 1e6,
        c[IN_FLIGHT_ASKS],
        c[IN_FLIGHT_NS] / 1e6,
        textures,
        mb(texture_bytes),
        mb(texture_pages),
        mb(crate::mips::given_up_bytes()),
        BREACHES.load(Relaxed),
    );
}


#[cfg(test)]
mod refusal_log_tests {
    use super::{
        must_note, refusal_line, starved_by_native_budget, starved_line, Refused, Refusals,
        REFUSALS_EVERY,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn no_refusal_means_no_info_line_or_lock() {
        let mut state = Refusals::new();
        let now = Instant::now();
        assert_eq!(state.note(now, Refused::default()), None);
        assert!(!must_note(Refused::default(), state.held()));
    }

    #[test]
    fn first_refusal_is_immediate_then_reports_are_limited_to_one_per_minute() {
        let mut state = Refusals::new();
        let now = Instant::now();
        let first = Refused { budget: 2, budget_bytes: 4 << 20, room: 1, room_bytes: 64 << 10 };
        assert_eq!(state.note(now, first), Some((first, None)));
        let during = Refused { budget: 3, budget_bytes: 5 << 20, room: 0, room_bytes: 0 };
        assert_eq!(state.note(now + Duration::from_secs(10), during), None);
        assert!(state.held());
        let later = state.note(now + REFUSALS_EVERY, Refused::default());
        assert_eq!(
            later,
            Some((Refused { budget: 3, budget_bytes: 5 << 20, room: 0, room_bytes: 0 }, Some(REFUSALS_EVERY)))
        );
        assert!(!state.held());
    }

    #[test]
    fn sustained_native_pool_pressure_warns_without_mislabeling_stream_budget() {
        let storm = Refused {
            budget: 28_034_417,
            budget_bytes: 4_842_576_000_000,
            room: 0,
            room_bytes: 0,
        };
        assert!(starved_by_native_budget(storm));
        for (n, warns) in [(4, false), (9_999, false), (10_000, true)] {
            let refused = Refused { budget: n, ..Refused::default() };
            assert_eq!(starved_by_native_budget(refused), warns);
        }
        let room_only = Refused { room: 1_000_000, ..Refused::default() };
        assert!(!starved_by_native_budget(room_only));

        let line = starved_line(storm, Some(Duration::from_secs(60)), 3977 << 20, 3977 << 20);
        assert!(line.contains("native total pool"));
        assert!(line.contains("28034417 loads were refused"));
        assert!(line.contains("in use 3977.0 MB of 3977.0 MB"));
        assert!(line.contains("in the last 60 s"));
        assert!(line.contains("stream_budget only scales texture and geometry categories"));
        assert!(!line.contains("--stream-budget"));
    }

    #[test]
    fn refusal_message_includes_bytes_and_current_budget() {
        let line = refusal_line(
            Refused { budget: 1, budget_bytes: 2 << 20, room: 3, room_bytes: 512 << 10 },
            None,
            1900 << 20,
            2048 << 20,
        );
        assert!(line.contains("1 refusal of 2.0 MB"));
        assert!(line.contains("3 of 0.5 MB for room"));
        assert!(line.contains("1900.0 MB of a 2048.0 MB budget"));
        assert!(line.contains("missing streamed models and textures"));
    }
}



#[cfg(test)]
mod budget_policy_tests {
    use super::{reserve_within_budget, scale_category_budget};

    #[test]
    fn category_targets_scale_against_the_native_pool_in_64k_units() {
        const MIB: u64 = 1 << 20;
        assert_eq!(scale_category_budget(4 * MIB, 2 * MIB, 8 * MIB), MIB);
        assert_eq!(scale_category_budget(4 * MIB, 8 * MIB, 8 * MIB), 4 * MIB);
        assert_eq!(scale_category_budget(4 * MIB, MIB, 0), 0);
        // 1,000,000 * 512,000 / 1,000,000 = 512,000;
        // round down to the 64 KiB granularity used by the title.
        assert_eq!(scale_category_budget(1_000_000, 512_000, 1_000_000), 458_752);
    }

    #[test]
    fn reservations_allow_exact_fit_and_reject_overflow_or_oversubscription() {
        assert_eq!(reserve_within_budget(100, 50, 150), Some(150));
        assert_eq!(reserve_within_budget(100, 51, 150), None);
        assert_eq!(reserve_within_budget(u64::MAX - 4, 8, u64::MAX), None);
        assert_eq!(reserve_within_budget(150, 0, 150), Some(150));
        assert_eq!(reserve_within_budget(151, 0, 150), None);
    }
}


#[cfg(test)]
mod pager_budget_regression_tests {
    use super::*;

    fn with_map_pool(
        budget: u64,
        pages: u32,
        test: impl FnOnce(&Locked<'_>, &mut State),
    ) {
        use windows_sys::Win32::System::Memory::{
            MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        struct Arena(*mut std::ffi::c_void);
        impl Drop for Arena {
            fn drop(&mut self) {
                // SAFETY: the reservation made below, no longer in use.
                assert_ne!(unsafe { VirtualFree(self.0, 0, MEM_RELEASE) }, 0);
            }
        }
        // SAFETY: reserves a private arena; State commits only its pages.
        let arena = Arena(unsafe {
            VirtualAlloc(std::ptr::null(), pages as usize * PAGE, MEM_RESERVE, PAGE_READWRITE)
        });
        assert!(!arena.0.is_null());
        let (mut used, mut peak, mut starved) = (0u64, 0u64, 0u8);
        extern "system" fn unlock(_: usize) {}
        let title = Title {
            lock: 0,
            lock_fn: 0,
            unlock_fn: unlock as *const () as usize,
            used: (&raw mut used) as usize,
            budget: (&raw const budget) as usize,
            starved: (&raw mut starved) as usize,
            peak: (&raw mut peak) as usize,
            categories: 0,
        };
        // This isolated pool has no concurrent users and needs no title lock.
        let t = Locked(&title);
        let mut st = State::new(arena.0 as usize, pages);
        test(&t, &mut st);
        assert!(t.used() <= t.budget());
        assert_eq!(t.used(), st.counted);
    }

    fn resource_map(virtuals: u8, sizes: &[u64]) -> Vec<u64> {
        let mut map = vec![0; 2 + 3 * sizes.len()];
        map[0] = u64::from(virtuals) | ((sizes.len() as u64 - u64::from(virtuals)) << 8);
        for (i, &size) in sizes.iter().enumerate() {
            map[4 + 3 * i] = size;
        }
        map
    }

    #[test]
    fn category_scaling_preserves_the_native_pool_for_required_loads() {
        const MIB: u64 = 1 << 20;
        with_map_pool(3977 * MIB, 2, |t, _| {
            let mut categories = [1029, 96, 100, 80, 100, 16, 8, 16, 1, 0].map(|mb| mb * MIB);
            let title = Title { categories: (&raw mut categories) as usize, ..*t.0 };
            // SAFETY: isolated live counters and category array, no workers.
            let changed = unsafe { scale_categories(&title, 2500 * MIB) }.unwrap();
            assert_eq!(categories, [
                678_232_064, 63_242_240, 65_863_680, 52_690_944, 65_863_680,
                10_485_760, 5_242_880, 10_485_760, 655_360, 0,
            ]);
            assert_eq!(changed[0], [1029 * MIB, categories[0]]);
            assert_eq!(t.budget(), 3977 * MIB);
            assert_eq!(reserve_within_budget(0, 3799 * MIB, t.budget()), Some(3799 * MIB));
        });
    }

    #[test]
    fn category_scaling_leaves_default_and_nonreducing_targets_alone() {
        const MIB: u64 = 1 << 20;
        for (native, target) in [
            (3977 * MIB, 0),
            (3977 * MIB, 3977 * MIB),
            (3977 * MIB, 6000 * MIB),
            (0, 2500 * MIB),
        ] {
            with_map_pool(native, 1, |t, _| {
                let original = [1029, 96, 100, 80, 100, 16, 8, 16, 1, 0].map(|mb| mb * MIB);
                let mut categories = original;
                let title = Title { categories: (&raw mut categories) as usize, ..*t.0 };
                // SAFETY: isolated live counters and category array.
                assert_eq!(unsafe { scale_categories(&title, target) }, None);
                assert_eq!(categories, original);
                assert_eq!(t.budget(), native);
            });
        }
    }

    #[test]
    fn map_reuses_both_small_page_classes_at_the_budget() {
        with_map_pool(2 * PAGE as u64, 4, |t, st| {
            let cpu = st.slots(t, 1, false).unwrap();
            let gpu = st.slots(t, 1, true).unwrap();
            assert_eq!(t.used(), t.budget());
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with two chunks and an isolated pool.
            assert!(unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(map[3] as usize, cpu + SLOT);
            assert_eq!(map[6] as usize, gpu + SLOT);
            assert_eq!(t.used(), 2 * PAGE as u64);
        });
    }

    #[test]
    fn map_uses_snapshotted_sizes_after_reserving_blocks() {
        with_map_pool(2 * PAGE as u64, 4, |t, st| {
            let mut map = resource_map(1, &[0, PAGE as u64]);
            let title = Title { used: (&raw mut map[4]) as usize, ..*t.0 };
            let aliased = Locked(&title);
            // SAFETY: a live map and counters in this isolated fixture.
            assert!(unsafe { alloc_map_locked(&aliased, st, map.as_mut_ptr().cast()) });
            assert_eq!(map[4], 2 * PAGE as u64);
            assert_eq!(aliased.used(), st.counted);
            assert_eq!(st.small.len(), 1);
            assert_eq!(st.small.values().next().unwrap().used, 1);
            assert!(!st.small.values().next().unwrap().gpu);
            assert_eq!(st.blocks.len(), 1);
            assert_eq!(st.blocks.values().next().unwrap().kind, Kind::Gpu);
            t.set_used(aliased.used());
        });
    }

    #[test]
    fn map_rollback_uses_snapshotted_sizes_after_charging_a_page() {
        with_map_pool(PAGE as u64, 2, |t, st| {
            let mut map = resource_map(1, &[0, SLOT as u64]);
            let title = Title { used: (&raw mut map[4]) as usize, ..*t.0 };
            let aliased = Locked(&title);
            // SAFETY: a live map and counters in this isolated fixture.
            assert!(!unsafe { alloc_map_locked(&aliased, st, map.as_mut_ptr().cast()) });
            assert_eq!(aliased.used(), 0);
            assert_eq!(st.counted, 0);
            assert!(st.small.is_empty());
            // SAFETY: the fixture's live pressure byte.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 1);
        });
    }

    #[test]
    fn map_reserves_blocks_before_charging_small_pages() {
        with_map_pool(2 * PAGE as u64, 4, |t, st| {
            let mut map = resource_map(2, &[PAGE as u64, SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with three chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            assert!(st.small.is_empty());
        });
        with_map_pool(3 * PAGE as u64, 4, |t, st| {
            let mut map = resource_map(2, &[PAGE as u64, SLOT as u64, SLOT as u64]);
            // SAFETY: the same map fits when all three pages can be charged.
            assert!(unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 3 * PAGE as u64);
            assert_eq!(st.blocks.len(), 1);
            assert_eq!(st.small.len(), 2);
        });
    }

    #[test]
    fn map_signals_pressure_when_separate_small_pages_exhaust_the_budget() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with two chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.small.is_empty());
            // SAFETY: the fixture's live pressure byte.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 1);
        });
    }

    #[test]
    fn map_does_not_treat_fragmented_slots_as_a_free_page() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let live = st.slots(t, 15, false).unwrap();
            let mut map = resource_map(1, &[2 * SLOT as u64]);
            // SAFETY: a live map with one chunk and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), PAGE as u64);
            assert_eq!(st.small[&st.page_of(live).unwrap()].used, 0x7fff);
        });
    }

    #[test]
    fn map_rollback_preserves_slots_owned_by_an_earlier_map() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let live = st.slots(t, 1, false).unwrap();
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: CPU slots fit, but the GPU chunk needs another page.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), PAGE as u64);
            assert_eq!(st.small.len(), 1);
            assert_eq!(st.small[&st.page_of(live).unwrap()].used, 1);
        });
    }

    #[test]
    fn map_returns_reserved_block_budget_after_arena_exhaustion() {
        with_map_pool(4 * PAGE as u64, 2, |t, st| {
            let mut map = resource_map(1, &[PAGE as u64; 3]);
            // SAFETY: a live map with three chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
        });
    }

    fn assert_overflowing_map_refused_before_allocation(sizes: &[u64]) {
        with_map_pool(u64::MAX, 4, |t, st| {
            let mut map = resource_map(1, sizes);
            let before = map.clone();
            // SAFETY: a live map and isolated pool; rejected sizes must not
            // reach the arena allocator, even with an unrestricted budget.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            assert!(st.small.is_empty());
            // Malformed metadata is an invariant violation, not budget starvation.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 0);
            assert_eq!(map, before);
        });
    }

    #[test]
    fn map_refuses_chunk_rounding_overflow_before_allocating() {
        for size in [u64::MAX, u64::MAX - 4095, u64::MAX - 0xFFFE] {
            assert_overflowing_map_refused_before_allocation(&[PAGE as u64, size]);
        }
    }

    #[test]
    fn map_refuses_block_reservation_sum_overflow_before_allocating() {
        assert_overflowing_map_refused_before_allocation(&[1 << 63, 1 << 63]);
        assert_overflowing_map_refused_before_allocation(&[PAGE as u64, u64::MAX - 0xFFFF]);
    }

    #[test]
    fn map_accepts_largest_roundable_size_before_checking_arena_capacity() {
        with_map_pool(u64::MAX, 2, |t, st| {
            let mut map = resource_map(1, &[u64::MAX - 0xFFFF]);
            let before = map.clone();
            // SAFETY: the size can be rounded and reserved without overflow;
            // the isolated two-page arena must refuse it for lack of room.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            // SAFETY: the fixture's live pressure byte. This is a room
            // refusal, not an invalid budget estimate.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 0);
            assert_eq!(map, before);
        });
    }


}


#[cfg(test)]
mod checked_arithmetic_tests {
    use super::{arena_pages, order_for, round64k, round64k_checked, Buddy, State, Kind, PAGE};

    #[test]
    fn arena_page_count_rejects_empty_and_unrepresentable_arenas() {
        assert_eq!(arena_pages(0), None);
        assert_eq!(arena_pages(PAGE - 1), None);
        assert_eq!(arena_pages(PAGE), Some(1));
        assert_eq!(arena_pages(PAGE + 4096), Some(1));
        let too_many = (u64::from(u32::MAX) + 1) * PAGE as u64;
        if let Ok(too_many) = usize::try_from(too_many) {
            assert_eq!(arena_pages(too_many), None);
        }
    }

    #[test]
    fn rounding_and_buddy_orders_never_wrap() {
        assert_eq!(round64k_checked(0), Some(0));
        assert_eq!(round64k_checked(1), Some(PAGE as u64));
        assert_eq!(round64k_checked(PAGE as u64 + 1), Some(2 * PAGE as u64));
        assert_eq!(round64k_checked(u64::MAX - 0xFFFF), Some(u64::MAX - 0xFFFF));
        assert_eq!(round64k_checked(u64::MAX - 0xFFFE), None);
        assert_eq!(round64k_checked(u64::MAX), None);
        assert_eq!(round64k(u64::MAX), u64::MAX & !0xFFFF);

        assert_eq!(order_for(0), 0);
        assert_eq!(order_for(1), 0);
        assert_eq!(order_for(PAGE as u64), 0);
        assert_eq!(order_for(PAGE as u64 + 1), 1);
        assert_eq!(order_for(((PAGE as u64) << 20) + 1), 21);
        assert_eq!(order_for(u64::MAX), 21);
    }

    #[test]
    fn buddy_refuses_orders_outside_its_table() {
        let mut buddy = Buddy::new(8);
        assert_eq!(buddy.take(21), None);
        buddy.give(0, 21);
        assert_eq!(buddy.take(0), Some(0));
    }

    #[test]
    fn page_lookup_rejects_addresses_beyond_u32_page_indices() {
        let state = State::new(0, u32::MAX);
        let beyond = (u64::from(u32::MAX) + 1) * PAGE as u64;
        assert_eq!(state.page_of(beyond as usize), None);
        assert_eq!(state.page_of(PAGE * 2), Some(2));
        assert_eq!(state.address(2), PAGE * 2);
    }

    #[test]
    fn zero_or_oversized_blocks_are_refused_without_touching_buddy_state() {
        let mut state = State::new(0x10_0000, 8);
        assert_eq!(state.block(0, Kind::Cpu), None);
        assert_eq!(state.block(((PAGE as u64) << 20) + 1, Kind::Cpu), None);
        assert!(state.blocks.is_empty());
        assert_eq!(state.buddy.take(3), Some(0));
    }
}
