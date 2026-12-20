//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - CPU-mapped windows may use local VRAM instead of a separate system-memory
//!   copy ([`reserve_mapped`]), while ordinary mirrored buffers use
//!   ([`reserve_card`]) and retain the conservative local-memory limit;
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// A more conservative target while system RAM is scarce: evict only cached,
    /// zero-user mip textures sooner, leaving more VRAM headroom for the driver.
    pub(crate) fn target_under_host_pressure(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 8).max(1 << 30))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: sampled usage, texture-heap size and
/// copies admitted since that sample.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
    /// Increased at each refreshed sample. A failed allocation can return
    /// its reservation only to the sample that admitted it.
    generation: u64,
    /// Card-memory copies admitted since this sample. Kept under LOOK's
    /// mutex so a refresh cannot reset the counter during a placement.
    placed: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look {
    frame: 0,
    at: None,
    figures: None,
    heaps: 0,
    generation: 0,
    placed: 0,
});

/// Keep the usage sample, heap size and admitted-copy bytes together.
/// Refresh on the first call each frame or after [`HELD`] during a load.
fn look() -> (Option<Figures>, u64, u64) {
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l);
    (l.figures, l.heaps, l.placed)
}

fn refresh_look(l: &mut Look) {
    let frame = crate::frame::current();
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return;
    }
    let asked = ASKED.load(Relaxed);
    l.figures = crate::host::host().and_then(|h| h.video_memory()).map(|[system, used, ..]| Figures {
        budget: if asked == 0 { system } else { system.min(asked) },
        system,
        used,
    });
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    l.generation = l.generation.wrapping_add(1);
    l.placed = 0;
    (l.frame, l.at) = (frame, Some(Instant::now()));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        larp_core::i18n::text("status.texture_drop_inactive").to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: count
/// texture-heap growth and copies already admitted since the last usage
/// sample. With no figures, allow growth.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look, placed) = look() else { return true };
    let placed = if crate::perf_flags::grow_counts_copies() { placed } else { 0 };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    growth_fits(f, placed, grown, bytes)
}

fn growth_fits(f: Figures, placed: u64, grown: u64, bytes: u64) -> bool {
    u128::from(f.used) + u128::from(placed) + u128::from(grown) + u128::from(bytes)
        <= u128::from(f.target())
}

/// The normal local-memory admission limit for a title-buffer mirror.
fn placement_limit(figures: Figures) -> u64 {
    figures.budget / 10 * 8
}

/// Admission limit for a CPU-mapped, GPU-local window. When physical RAM
/// or the DXGI non-local budget is under pressure, allow these no-staging
/// copies to use up to 90% of the local budget, never below the existing
/// conservative limit. Ordinary mirrors retain their system-memory staging copy.
fn mapped_placement_limit(figures: Figures, memory_pressure: bool) -> u64 {
    let normal = placement_limit(figures);
    if memory_pressure {
        normal.max(figures.target().min(figures.budget / 10 * 9))
    } else {
        normal
    }
}

/// A temporary reservation in the current budget sample. Failed D3D12
/// allocations return their reservation; successful ones keep it until the
/// next DXGI usage sample includes the allocation.
pub(crate) struct Placement {
    bytes: u64,
    generation: u64,
    committed: bool,
}

impl Placement {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for Placement {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if look.generation == self.generation {
            look.placed = look.placed.saturating_sub(self.bytes);
        }
    }
}

/// Reserve local VRAM for the optional device-local side of a mirrored title buffer.
pub(crate) fn reserve_card(bytes: u64) -> Option<Placement> {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    let generation = look.generation;
    let Some(figures) = look.figures else {
        return Some(Placement { bytes: 0, generation, committed: false });
    };
    let used = u128::from(figures.used) + u128::from(look.placed) + u128::from(bytes);
    if used > u128::from(placement_limit(figures)) {
        return None;
    }
    look.placed = look.placed.saturating_add(bytes);
    Some(Placement { bytes, generation, committed: false })
}

/// Reserve local VRAM for a CPU-mapped window. It can replace a separate
/// non-local host allocation, so its limit adapts to combined host-memory pressure.
pub(crate) fn reserve_mapped(bytes: u64) -> Option<Placement> {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    let Some(figures) = look.figures else {
        return Some(Placement { bytes: 0, generation: look.generation, committed: false });
    };
    let generation = look.generation;
    let limit = mapped_placement_limit(figures, crate::host::host_memory_pressure());
    let used = u128::from(figures.used) + u128::from(look.placed) + u128::from(bytes);
    if used > u128::from(limit) {
        return None;
    }
    look.placed = look.placed.saturating_add(bytes);
    Some(Placement { bytes, generation, committed: false })
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| alias_share_for_budget(f.budget))),
    })
}

/// Pack small GPU-side host copies into 256 KiB heaps on AMD cards below
/// 17 GiB of reported budget. `LARP_PACK_COPIES=1|0` overrides the card rule.
pub(crate) fn pack_copies() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_PACK_COPIES").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    static BY_CARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_CARD.get() {
        Some(&pack) => pack,
        None => figures().is_some_and(|f| {
            *BY_CARD.get_or_init(|| packs_on(crate::host::host().is_some_and(|h| h.is_amd()), f.budget))
        }),
    })
}

fn packs_on(amd: bool, budget: u64) -> bool {
    amd && budget < ALIAS_SHARE_UNDER
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): as a Series S, with a host copy each, the layer held
/// 9.4 to 9.7 GB on the card. (The system's budget is under the card's
/// size: a card of 10 GB has about 9.)
const SHARE_UNDER: u64 = 10 << 30;

/// Alias-pool copies can share on cards up to 16 GiB. Keep this separate
/// from SHARE_UNDER: that smaller threshold still controls tight-budget
/// allocator choices elsewhere.
const ALIAS_SHARE_UNDER: u64 = 17 << 30;

fn alias_share_for_budget(budget: u64) -> bool {
    budget < ALIAS_SHARE_UNDER
}

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        format!(
            "; the streamed textures' heaps: {blocks} of {} MB, {} MB in heaps of one texture",
            mb(crate::texheap::block()),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}


#[cfg(test)]
mod growth_accounting_tests {
    use super::*;

    fn figures(budget: u64, used: u64) -> Figures {
        Figures { budget, system: budget, used }
    }

    #[test]
    fn alias_pool_sharing_includes_16_gib_cards_without_changing_tight_budget_threshold() {
        assert!(alias_share_for_budget(10 << 30));
        assert!(alias_share_for_budget(15 << 30));
        assert!(alias_share_for_budget(16 << 30));
        assert!(!alias_share_for_budget(17 << 30));
        assert_eq!(SHARE_UNDER, 10 << 30);
    }

    #[test]
    fn small_copy_packing_is_limited_to_amd_cards_up_to_16_gib() {
        assert!(packs_on(true, 8 << 30));
        assert!(packs_on(true, 15 << 30));
        assert!(packs_on(true, 16 << 30));
        assert!(!packs_on(true, 17 << 30));
        assert!(!packs_on(false, 8 << 30));
    }

    #[test]
    fn texture_growth_counts_admitted_copies_between_usage_samples() {
        let f = figures(16 << 30, 0);
        let target = f.target();
        let used = target - (128 << 20);
        assert!(growth_fits(f, 32 << 20, 32 << 20, 64 << 20));
        assert!(growth_fits(figures(16 << 30, used), 32 << 20, 32 << 20, 64 << 20));
        assert!(!growth_fits(figures(16 << 30, used), 64 << 20, 32 << 20, 64 << 20));
        assert!(growth_fits(f, 0, 0, target));
        assert!(!growth_fits(f, 0, 0, target + 1));
        assert!(!growth_fits(figures(16 << 30, used), 32 << 20, 32 << 20, (64 << 20) + 1));
    }

    #[test]
    fn texture_growth_accounting_cannot_overflow_u64() {
        let f = figures(u64::MAX, u64::MAX - (1 << 20));
        assert!(!growth_fits(f, u64::MAX, u64::MAX, u64::MAX));
    }

    #[test]
    fn non_local_pressure_prioritizes_directly_mapped_windows() {
        let f = figures(16 << 30, 0);
        let normal = placement_limit(f);
        let under_pressure = mapped_placement_limit(f, true);
        assert_eq!(normal, (16u64 << 30) / 10 * 8); // 80% of 16 GiB.
        assert_eq!(under_pressure, (16 << 30) / 10 * 9);
        assert!(under_pressure > normal);
        assert!(under_pressure <= f.target());
        assert_eq!(mapped_placement_limit(f, false), normal);
    }

    #[test]
    fn mapped_window_limit_remains_bounded_for_small_budgets() {
        let f = figures(512 << 20, 0);
        let limit = mapped_placement_limit(f, true);
        assert!(limit <= f.budget);
        assert!(limit >= placement_limit(f));
    }
}
