//! Host pipelines are made by workers, from the start on: every pipeline
//! the list of an earlier run names ([`listed`], `super::created`) and
//! every one the title creates is queued at once, and the title is kept at
//! its menu until the queue is empty ([`holding_input`]), with the count
//! across the top of the picture ([`progress`]). Translating a shader and
//! the host driver's compile take from milliseconds to seconds each, and
//! the title draws with any of its 84,000 pipelines with no word before:
//! made at the first draw, each held the title's thread for its making
//! (one run: 1,050 first uses in 19 minutes of driving, 809 made by
//! title threads).
//!
//! A draw or dispatch whose pipeline is still not made (a first run has no
//! list, and the title creates its second batch 23 s before its world)
//! asks for it ahead of the queue and waits ([`ready`]).
//!
//! A graphics pipeline made before any draw asked for it is released as
//! soon as it is made ([`Pending::make`]): what its making leaves is its
//! cached blob on disk (`super::blobs`), compiled if the host had none or
//! refused the one it had, and the first draw with it makes it again from
//! that blob, in milliseconds, on the thread that asks ([`claim`]). Kept
//! alive, each of the 95,000 held its own cache of the driver's code and
//! its SPIR-V in the host's memory for the whole run (11.7 GB resident in
//! one run, the size of the blobs on disk), for the few thousand a
//! session draws with.
//!
//! A compute pipeline is kept from its making on, as the title holds its
//! own: it creates each of its few thousand before its world. They are the
//! slowest to make again from a blob, a thread that dispatches with one not
//! made makes it itself, and a dispatch dropped meanwhile loses what later
//! passes and frames read ([`Pending::lasting`]). With `LARP_DEFER_CACHED_COMPUTE=1`
//! and a supported title watchdog, an existing cached compute pipeline is
//! loaded on first dispatch. Newly compiled compute pipelines stay resident.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state).
    key: String,
    /// The frame a draw or dispatch first asked for it in ([`first_ask`]).
    asked: AtomicU64,
    /// It was made with nothing asking for it and released
    /// ([`Pending::make`]): the title's creation of it queues it no more
    /// ([`queue`]), the first draw or dispatch with it does.
    warmed: AtomicBool,
    /// Created by the title during world loading, after the menu hold and
    /// before render phases are built. Kept resident within the commit cap.
    world: AtomicBool,
    /// Draws and dispatches dropped while it was being made: how many, the
    /// first and the last frame ([`note_dropped`]).
    #[cfg(feature = "diagnostics")]
    dropped: Mutex<Option<(u64, u64, u64)>>,
    /// Queued in the first lane for a drawn hold and not finished yet.
    first: AtomicBool,
    /// The quad mask variant of this one's pipeline ([`Pending::quad_of`]),
    /// made with its graphics state.
    base: Option<Arc<Pending>>,
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let key = key_of(shaders.iter().map(|s| (s.stage, s.hash.as_str())), graphics.as_deref());
        Pending {
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            made: OnceLock::new(),
            key,
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            first: AtomicBool::new(false),
            world: AtomicBool::new(false),
            base: None,
        }
    }

    /// What the quad mask variant of `base`'s host pipeline is made from
    /// (`super::quad_pipeline`): the same shaders and graphics state, and a key
    /// of its own.
    pub(crate) fn quad_of(base: &Arc<Pending>) -> Pending {
        Pending {
            shaders: base.shaders.clone(),
            graphics: None,
            queue_state: AtomicU8::new(NOT_QUEUED),
            made: OnceLock::new(),
            key: quad_key(&base.key),
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            first: AtomicBool::new(false),
            world: AtomicBool::new(false),
            base: Some(base.clone()),
        }
    }

    /// What identifies it across runs ([`key_of`]).
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// Makes the host pipeline, and keeps it if it is a compute pipeline,
    /// if a draw has asked for it or if it cannot be made (which is kept
    /// as the answer); a graphics pipeline nothing has asked for is
    /// released, its blob on disk, and stands as not queued again. That
    /// choice is made under the queue's lock, where a first ask queues it
    /// ([`start`]): an ask before the choice is seen by it, and one after
    /// finds the pipeline not queued.
    fn make(&self) {
        if self.made.get().is_some() {
            return;
        }
        // Skip a pipeline only after AMD's compiler guard has recorded it
        // crashing in two runs with the same shader/driver fingerprint.
        if is_bad_key(&self.key) {
            SKIPPED_BAD.fetch_add(1, Ordering::Relaxed);
            PRELOAD_SKIPPED_POLICY.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(pipeline = %self.key, shaders = ?self.shaders,
                "pipeline: not made, the driver's compiler crashed on it before (LARP_WARM_BAD=0: the list is unread)");
            let _ = self.made.set(None);
            let (lock, done) = &DONE;
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            done.notify_all();
            return;
        }
        if let Some(why) = left_out(&self.shaders) {
            PRELOAD_SKIPPED_POLICY.fetch_add(1, Ordering::Relaxed);
            tracing::info!(pipeline = %self.key, reason = why, "pipeline: left out");
            let _ = self.made.set(None);
            let (lock, done) = &DONE;
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            done.notify_all();
            return;
        }
        let host = || match &self.base {
            None => HostPipeline::new(&self.shaders, self.graphics.as_deref(), false),
            Some(base) => {
                let made = HostPipeline::new(&self.shaders, base.graphics.as_deref(), true);
                if let Some(p) = &made {
                    tracing::debug!(shaders = ?self.shaders, pixel_stage_added = p.quad_stage, "quad mask variant: made");
                    #[cfg(feature = "diagnostics")]
                    crate::draw::quad_variant_made(p.quad_stage);
                }
                made
            }
        };
        // A graphics pipeline nothing has asked for is made only for its
        // blob (released below), so not at all when its blob is there
        // already (`super::blobs::unless_on_disk`): at a start after the
        // first, the listed ones were all read and created from their blobs
        // and released again, 102,687 in 43 to 47 s of the menu's hold
        // (two runs: 17 GB of blobs read). A draw asking for it
        // since makes it now; one asking later finds it released.
        // Only defer a cached compute pipeline when dispatch is guaranteed to wait.
        // The heartbeat may not yet be installed when the first warm-up workers start.
        static DEFER_COMPUTE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            std::env::var("LARP_DEFER_CACHED_COMPUTE").as_deref() == Ok("1")
        });
        // Pipelines used by draws in an earlier run must be made even
        // when their blob is present, and kept resident for the session.
        // Other unasked graphics pipelines remain warm-only and are released.
        let drawn = !self.computes() && (self.shaders.iter().any(|shader| shader.cull) || (keep_drawn() && drawn_before(&self.key)));
        let world_candidate = !self.computes() && self.world.load(Ordering::Relaxed);
        let world = world_candidate && keep_world_pipeline();
        // Once commit headroom falls below its floor, stop treating this
        // pipeline as a world-retention candidate; a warmed blob then stays
        // warm-only instead of being repeatedly re-queued.
        if world_candidate && !world {
            self.world.store(false, Ordering::Relaxed);
        }
        let offline_preload = OFFLINE_PRELOAD.load(Ordering::Relaxed);
        let rebuilding_manifest = offline_preload && super::manifest::rebuilding();
        // During offline preload, also treat a manifest rebuild as warm-only.
        // blobs::pipeline derives the blob name before checking the on-disk cache,
        // so an existing blob can be mapped into the rebuilt manifest without
        // materializing the D3D12 PSO. Missing blobs still take the normal create
        // path, and runtime use still validates the blob with the driver.
        let mut expected = if rebuilding_manifest {
            super::manifest::expected(&self.key)
        } else {
            None
        };
        let warming = self.asked.load(Ordering::Relaxed) == u64::MAX
            && !world
            && (if offline_preload {
                // A native compute pipeline library is populated by the offline
                // process itself. Those PSOs must be materialized from their
                // cached blobs once, then serialized for fast in-game loads.
                // Graphics pipelines continue to use the lightweight blob-only
                // warm-up and are not materialized here.
                !self.computes() || !super::blobs::compute_library_available()
            } else if self.computes() {
                *DEFER_COMPUTE && HEARTBEAT.load(Ordering::Relaxed) != 0 && waits_for_all()
            } else {
                !drawn
            });
        if warming && expected.is_none() {
            expected = super::manifest::expected(&self.key);
        }
        let decision = super::manifest::warm_decision(
            super::manifest::mode(),
            warming,
            expected.is_some(),
            expected.as_deref().is_some_and(super::blobs::on_disk),
        );

        // A matching manifest entry and a present driver blob let us finish
        // this warm-up item without rebuilding its HostPipeline description.
        // If a draw races this decision, leave it queued for the normal path.
        if decision == super::manifest::Warm::Skip {
            let released = {
                let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
                if !asked {
                    self.warmed.store(true, Ordering::Relaxed);
                    self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
                }
                !asked
            };
            if released {
                super::manifest::SKIPPED.fetch_add(1, Ordering::Relaxed);
                PRELOAD_SKIPPED_MANIFEST.fetch_add(1, Ordering::Relaxed);
                let (lock, done) = &DONE;
                let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                done.notify_all();
                return;
            }
        }

        // Only the startup catalog enters this guard. A draw racing the
        // sample is rechecked under QUEUE's lock and is still made normally.
        // World-load retention has its own cap and compute pipelines keep
        // their existing policy.
        let startup_graphics = HOLD.load(Ordering::Relaxed)
            && self.asked.load(Ordering::Relaxed) == u64::MAX
            && !self.computes()
            && !world;
        if startup_graphics {
            if let Err(reason) = preload_allowed_for(drawn) {
                let released = {
                    let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                    let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
                    if !asked {
                        self.warmed.store(true, Ordering::Relaxed);
                        self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
                    }
                    !asked
                };
                if released {
                    match reason {
                        PreloadStop::SystemMemory => PRELOAD_DEFERRED_RAM.fetch_add(1, Ordering::Relaxed),
                        PreloadStop::CardMemory => PRELOAD_DEFERRED_GPU.fetch_add(1, Ordering::Relaxed),
                    };
                    // The first actual draw uses REQUESTED priority and is not
                    // blocked by the warmed marker. It compiles this PSO on demand.
                    let (lock, done) = &DONE;
                    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                    done.notify_all();
                    return;
                }
            }
        }
        // Capture the blob name even when unless_on_disk deliberately passes
        // over creation. It is the value the next run will validate.
        let describe = || {
            super::blobs::forget_last_name();
            let made = host();
            let name = super::blobs::take_last_name();
            if let (super::manifest::Warm::Verify, Some(expected)) = (decision, expected.as_deref()) {
                super::manifest::verified(&self.key, expected, name.as_deref());
            }
            if name.is_some() {
                super::manifest::note(&self.key, name);
            }
            made
        };
        let (mut made, passed) = super::blobs::unless_on_disk(warming, describe);
        if passed {
            let released = {
                let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
                if !asked {
                    self.warmed.store(true, Ordering::Relaxed);
                    self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
                }
                !asked
            };
            if released {
                let (lock, done) = &DONE;
                let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                done.notify_all();
                return;
            }
            made = describe();
        }
        let compute = made.is_some() && self.computes();
        if drawn && made.is_some() && !offline_preload {
            KEPT_DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        // The offline child exits after writing the blob. It has no title
        // dispatches or draws that require a resident PSO, so release compute
        // and drawn pipelines too; this bounds memory while rehydrating a
        // large manifest.
        let keep = made.is_none() || (!offline_preload && (compute || drawn || world)) || {
            let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
            if !asked {
                self.warmed.store(true, Ordering::Relaxed);
                self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
            }
            asked
        };
        if keep {
            if world && made.is_some() {
                WORLD_LOAD_KEPT.fetch_add(1, Ordering::Relaxed);
            }
            let kept = if compute { &KEPT_COMPUTE } else { &KEPT_FOR_DRAWS };
            kept.fetch_add(u64::from(made.is_some()), Ordering::Relaxed);
            let _ = self.made.set(made);
        } else {
            RELEASED.fetch_add(1, Ordering::Relaxed);
            drop(made);
        }
        {
            let (lock, done) = &DONE;
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            done.notify_all();
        }
        #[cfg(feature = "diagnostics")]
        if let Some((count, first, last)) = self.dropped.lock().unwrap_or_else(|e| e.into_inner()).take() {
            tracing::debug!(
                count,
                first,
                last,
                shaders = %self.named(),
                "pipeline: made after draws or dispatches with it were dropped while it was being made"
            );
        }
    }

    /// Whether it is a compute pipeline.
    fn computes(&self) -> bool {
        matches!(self.shaders.as_slice(), [only] if only.stage == "compute")
    }

    /// Whether a previous run actually used this pipeline before the title
    /// starts taking input: draws for graphics, dispatches for compute.
    fn first_lane(&self) -> bool {
        if self.shaders.iter().any(|shader| shader.cull) {
            true
        } else if self.computes() {
            let dispatched = dispatched_list();
            dispatched.is_empty() || dispatched.contains(&self.key)
        } else {
            drawn_before(&self.key)
        }
    }


    /// Whether what a draw or dispatch with it would have written can be
    /// lost for good when it is dropped ([`wait_lasting`]): a dispatch's
    /// results are read by later passes and frames, and the title's
    /// decoration bake draws its characters' skin once, while it loads.
    fn lasting(&self) -> bool {
        self.computes()
            || self.shaders.iter().any(|s| s.cull || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str()))
    }

    /// Its shaders with the title's names for them, from their containers
    /// (diagnostics).
    #[cfg(feature = "diagnostics")]
    fn named(&self) -> String {
        let named: Vec<String> = self
            .shaders
            .iter()
            .map(|s| {
                let container = s.source_container();
                let name = container.as_deref().and_then(entry_name).unwrap_or("?");
                format!("{} {} {}", s.stage, s.hash, name)
            })
            .collect();
        named.join(", ")
    }
}

/// What identifies a title pipeline across runs: its shaders, by stage and
/// container hash, and all its graphics state holds.
pub(crate) fn key_of<'a>(shaders: impl Iterator<Item = (&'a str, &'a str)>, graphics: Option<&GraphicsState>) -> String {
    let mut key = blake3::Hasher::new();
    for (stage, hash) in shaders {
        key.update(stage.as_bytes());
        key.update(hash.as_bytes());
    }
    key.update(graphics.map(|g| g.describe()).unwrap_or_default().as_bytes());
    key.finalize().to_hex()[..32].to_owned()
}

/// The title's name of a shader (`PS_<name>_<hash>_Wrapped`), as its
/// container holds it (diagnostics).
#[cfg(feature = "diagnostics")]
fn entry_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let end = container.windows(END.len()).position(|w| w == END)? + END.len();
    let start = container[..end]
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |i| i + 1);
    std::str::from_utf8(&container[start..end]).ok()
}

/// A draw or dispatch with `p` was dropped while it was being made
/// (diagnostics): its first such drop is said at once, with the shaders'
/// names; how many there were, and in which frames, when it is made. (The
/// frame lines' counts of drops by reason cover one second in five.)
#[cfg(feature = "diagnostics")]
pub(crate) fn note_dropped(p: &Pending) {
    let frame = crate::frame::current();
    let mut dropped = p.dropped.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((count, _, last)) = dropped.as_mut() {
        *count += 1;
        *last = frame;
        return;
    }
    *dropped = Some((1, frame, frame));
    drop(dropped);
    tracing::debug!(
        frame,
        lasting = p.lasting(),
        shaders = %p.named(),
        "pipeline: a draw or dispatch dropped while it is being made (the first with this pipeline)"
    );
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// Graphics pipelines kept for the draws that asked for them, compute
/// pipelines (all kept), and the graphics pipelines released as soon as
/// made because nothing had asked ([`Pending::make`]).
static KEPT_FOR_DRAWS: AtomicU64 = AtomicU64::new(0);
static KEPT_COMPUTE: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
/// Graphics pipelines kept because earlier runs' draws used them.
static KEPT_DRAWN: AtomicU64 = AtomicU64::new(0);

/// LARP_KEEP_DRAWN (default on): keep graphics pipelines draws used in
/// earlier runs instead of releasing them immediately after warming.
fn keep_drawn() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_KEEP_DRAWN").map_or(true, |v| v.trim() != "0" && !v.eq_ignore_ascii_case("off"));
        tracing::info!(on, "pipelines: retain graphics pipelines used by earlier runs (LARP_KEEP_DRAWN)");
        on
    })
}

/// The graphics pipeline keys drawn by earlier runs, read once.
fn drawn_list() -> &'static HashSet<String> {
    static DRAWN: OnceLock<HashSet<String>> = OnceLock::new();
    DRAWN.get_or_init(|| {
        if !keep_drawn() {
            return HashSet::new();
        }
        let (drawn, session) = super::created::drawn();
        tracing::info!(count = drawn.len(), session, "pipelines: previously drawn graphics pipelines eligible for retention");
        drawn
    })
}

/// Whether a previous run drew with this exact graphics pipeline key.
fn drawn_before(key: &str) -> bool {
    drawn_list().contains(key)
}

/// A preload may leave unasked graphics pipelines for first use when either
/// system-memory or GPU-memory headroom reaches its safety floor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreloadStop {
    SystemMemory,
    CardMemory,
}

/// Previously drawn pipelines are worth warming for as long as 2 GiB of
/// physical/commit headroom remains. Never-used pipelines are bulk warm-up
/// work and stop earlier, at 4 GiB, so they cannot consume the game's reserve.
const PRELOAD_DRAWN_FLOOR: u64 = 2 << 30;
const PRELOAD_UNSEEN_FLOOR: u64 = 4 << 30;
// Loading an existing driver blob is lighter than compiling a new PSO. During
// a manifest rehydration, retain a 2 GiB physical/commit reserve and release
// every offline PSO after its blob name has been recorded.
const PRELOAD_REBUILD_FLOOR: u64 = 2 << 30;
const PRELOAD_CARD_TENTHS: u64 = 6;
const PRELOAD_SAMPLE_STRIDE: u64 = 32;

struct PreloadGroup {
    checks: AtomicU64,
    exhausted: AtomicBool,
}

impl PreloadGroup {
    const fn new() -> Self {
        Self { checks: AtomicU64::new(0), exhausted: AtomicBool::new(false) }
    }
}

struct PreloadChecks {
    drawn: PreloadGroup,
    unseen: PreloadGroup,
    card_stopped: AtomicBool,
}

impl PreloadChecks {
    const fn new() -> Self {
        Self {
            drawn: PreloadGroup::new(),
            unseen: PreloadGroup::new(),
            card_stopped: AtomicBool::new(false),
        }
    }

    fn allows(
        &self,
        drawn: bool,
        floor: u64,
        memory: impl FnOnce() -> Option<(u64, u64)>,
        card_memory: impl FnOnce() -> Option<(u64, u64)>,
    ) -> Result<(), PreloadStop> {
        let group = if drawn { &self.drawn } else { &self.unseen };
        if group.exhausted.load(Ordering::Relaxed) {
            return Err(PreloadStop::SystemMemory);
        }
        if self.card_stopped.load(Ordering::Relaxed) {
            return Err(PreloadStop::CardMemory);
        }
        if group.checks.fetch_add(1, Ordering::Relaxed).is_multiple_of(PRELOAD_SAMPLE_STRIDE) {
            let headroom = memory();
            if !preload_headroom_allows(headroom, floor) {
                if !group.exhausted.swap(true, Ordering::Relaxed) {
                    let (commit_mb, physical_mb) = headroom.map_or((0, 0), |(commit, physical)| {
                        (commit >> 20, physical >> 20)
                    });
                    tracing::info!(
                        drawn,
                        floor_mb = floor >> 20,
                        commit_headroom_mb = commit_mb,
                        physical_available_mb = physical_mb,
                        "pipelines: RAM headroom reached preload floor; remaining pipelines in this group will compile on demand"
                    );
                }
                return Err(PreloadStop::SystemMemory);
            }
            let card = card_memory();
            if !preload_card_allows(card) {
                if !self.card_stopped.swap(true, Ordering::Relaxed) {
                    let (budget_mb, used_mb) = card.map_or((0, 0), |(budget, used)| {
                        (budget >> 20, used >> 20)
                    });
                    tracing::info!(
                        drawn,
                        card_budget_mb = budget_mb,
                        card_used_mb = used_mb,
                        ceiling_mb = (budget_mb / 10) * PRELOAD_CARD_TENTHS,
                        "pipelines: card memory reached the preload ceiling; remaining pipelines will compile on demand"
                    );
                }
                return Err(PreloadStop::CardMemory);
            }
        }
        Ok(())
    }
}

fn preload_headroom_allows(headroom: Option<(u64, u64)>, floor: u64) -> bool {
    headroom.is_none_or(|(commit, physical)| commit >= floor && physical >= floor)
}

fn preload_card_allows(card: Option<(u64, u64)>) -> bool {
    card.is_none_or(|(budget, used)| used <= budget / 10 * PRELOAD_CARD_TENTHS)
}

static PRELOAD: PreloadChecks = PreloadChecks::new();

/// Pipelines intentionally deferred by the offline preload's memory reserves.
static PRELOAD_DEFERRED_RAM: AtomicU64 = AtomicU64::new(0);
static PRELOAD_DEFERRED_GPU: AtomicU64 = AtomicU64::new(0);
/// Warm pipelines already represented by a verified driver-cache manifest.
static PRELOAD_SKIPPED_MANIFEST: AtomicU64 = AtomicU64::new(0);
/// Pipelines intentionally excluded by an AMD workaround or prior-crash quarantine.
static PRELOAD_SKIPPED_POLICY: AtomicU64 = AtomicU64::new(0);

fn preload_allowed_for(drawn: bool) -> Result<(), PreloadStop> {
    let rebuilding = OFFLINE_PRELOAD.load(Ordering::Relaxed) && super::manifest::rebuilding();
    let floor = if rebuilding {
        PRELOAD_REBUILD_FLOOR
    } else if drawn {
        PRELOAD_DRAWN_FLOOR
    } else {
        PRELOAD_UNSEEN_FLOOR
    };
    PRELOAD.allows(
        drawn,
        floor,
        || Some((left_to_commit()?, available_physical_ram()?)),
        || crate::cardmem::figures().map(|figures| (figures.budget, figures.used)),
    )
}

/// The compute pipeline keys dispatched by earlier runs, read once.
fn dispatched_list() -> &'static HashSet<String> {
    static DISPATCHED: OnceLock<HashSet<String>> = OnceLock::new();
    DISPATCHED.get_or_init(|| {
        if !keep_drawn() {
            return HashSet::new();
        }
        let dispatched = super::created::dispatched();
        tracing::info!(
            count = dispatched.len(),
            "pipelines: previously dispatched compute pipelines eligible for the first lane"
        );
        dispatched
    })
}

/// Minimum number of previously drawn graphics pipelines for a drawn hold.
const DRAWN_HOLD_MIN: usize = 200;

/// LARP_PIPELINE_HOLD=drawn holds the title only for previously drawn and
/// dispatched pipelines. Offline preload always keeps the complete hold.
fn parse_hold_drawn(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("drawn"))
}

fn hold_drawn() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("LARP_PRELOAD").is_some_and(|v| v != "0") {
            return false;
        }
        if !parse_hold_drawn(std::env::var("LARP_PIPELINE_HOLD").ok().as_deref()) {
            tracing::info!("pipelines: the title is held until every queued pipeline is made (LARP_PIPELINE_HOLD=all)");
            return false;
        }
        let drawn = drawn_list().len();
        if drawn < DRAWN_HOLD_MIN {
            tracing::warn!(
                drawn,
                needed = DRAWN_HOLD_MIN,
                keep_drawn = keep_drawn(),
                "pipelines: LARP_PIPELINE_HOLD=drawn, but the drawn list is too short; falling back to all"
            );
            return false;
        }
        let dispatched = dispatched_list().len();
        tracing::info!(
            drawn,
            dispatched,
            every_compute_pipeline = dispatched == 0,
            "pipelines: the title is held for previously drawn/dispatched pipelines; the rest compiles in the background"
        );
        true
    })
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Waiting allowed per title frame, over all threads.
const WAIT_BUDGET: Duration = Duration::from_millis(500);

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    let frame = crate::frame::current();
    if p.asked.load(Ordering::Relaxed) == u64::MAX
        && p.asked.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok()
        && let Some(base) = &p.base
    {
        // The next start makes the variant with its pipeline ([`listed`]).
        super::created::note_quad(&base.key);
    }
    if p.made.get().is_none() {
        start(p, REQUESTED);
        if !p.lasting() && let Some(budget) = pipeline_wait_budget() {
            // Keep the frame bound on every attempt. A non-lasting graphics
            // draw may be omitted until its worker finishes; making the
            // title thread wait for the full driver compile would turn the
            // same pipeline miss into a visible hitch on the next frame.
            wait_budgeted(p, frame, budget);
        } else if waits_for_all() {
            wait_for(p, frame);
        } else {
            wait(p, frame);
            if p.made.get().is_none() && p.lasting() && p.asked.load(Ordering::Relaxed) == frame {
                wait_lasting(p, frame);
            }
        }
    }
    let made = p.made.get()?.as_ref()?;
    if p.computes() {
        super::created::note_dispatched(&p.key);
    }
    if p.graphics.is_some() || p.base.is_some() {
        super::created::note_drawn(&p.key);
    }
    if let Some(base) = &p.base {
        super::created::note_drawn(&base.key);
    }
    Some(made)
}

fn parse_wait_budget(raw: Option<&str>) -> Option<Duration> {
    let ms = raw?.trim().parse::<u64>().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

fn pipeline_wait_budget_for(raw: Option<&str>, amd: bool) -> Option<Duration> {
    match raw {
        Some(value) => parse_wait_budget(Some(value)),
        None if amd => Some(Duration::from_millis(8)),
        None => None,
    }
}

/// A per-frame wait bound (`LARP_PIPELINE_WAIT_MS=<ms>`) for non-lasting
/// graphics pipelines. Native AMD defaults to 8 ms; other hosts retain the
/// full wait path unless explicitly configured. Set 0 to disable the bound.
fn pipeline_wait_budget() -> Option<Duration> {
    static BUDGET: OnceLock<Option<Duration>> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let raw = std::env::var("LARP_PIPELINE_WAIT_MS").ok();
        let default_for_amd = raw.is_none() && amd_host();
        let budget = pipeline_wait_budget_for(raw.as_deref(), default_for_amd);
        if let Some(d) = budget {
            tracing::info!(
                budget_ms = d.as_millis() as u64,
                default_for_amd,
                "pipelines: non-lasting graphics draws are bounded per frame while their PSO is made"
            );
        } else if raw.is_some() {
            tracing::info!("pipelines: per-frame graphics pipeline wait budget disabled (LARP_PIPELINE_WAIT_MS)");
        }
        budget
    })
}

/// Whether a draw or dispatch whose pipeline is being made waits for it,
/// however long that takes: nothing is dropped for a pipeline that is
/// being made. On where the title's watchdog can be fed
/// ([`feed_watchdog_at`]: this build of the title); otherwise the frame's
/// budget ([`wait`]) and the waits past it ([`wait_lasting`]).
///
/// Two cold runs dropped the first frames of work the title
/// sets up once and then carries from frame to frame (hair strands, the
/// sky's and the lights' caches), and stayed wrong minutes after every
/// pipeline was made (hair broken, the scene darker); a warm run,
/// same build, dropped almost nothing and was right. A warm run's late
/// pipeline is rare (18 first drops in all of it) and costs one load or
/// compile (a tenth of a second mostly; graphics ones are made on the
/// waiting thread), so it is waited for too.
fn waits_for_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = HEARTBEAT.load(Ordering::Relaxed) != 0;
        tracing::info!(
            on,
            "pipelines: draws and dispatches wait for every pipeline being made, however long (where the title's \
             watchdog is fed)"
        );
        on
    })
}

/// The title's watchdog heartbeat (0: not known for this build).
static HEARTBEAT: AtomicUsize = AtomicUsize::new(0);

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`).
pub(crate) fn feed_watchdog_at(at: usize) {
    HEARTBEAT.store(at, Ordering::Relaxed);
    feeder();
}

/// Whether the watchdog is fed for the whole run and not only while a title
/// thread waits for a pipeline: with GPU-based validation on
/// (`LARP_D3D12_GBV` with the debug layer; `crate::host`). Validation
/// patches every shader, a pipeline's first use then takes a third of a
/// second to a second with no title thread in [`wait_for`], and the
/// world's first frame outlasts the watchdog's 30 seconds (one run
/// was ended by the watchdog). A frame's time under validation
/// says nothing the watchdog should judge.
fn feeds_always() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_D3D12_DEBUG").is_some()
            && std::env::var_os("LARP_D3D12_GBV").is_some()
    })
}

/// Title threads waiting in [`wait_for`] now.
static IN_WAIT: AtomicU64 = AtomicU64::new(0);

/// A wait long enough to hitch, after input has been returned.
const LONG_WAIT: Duration = Duration::from_millis(250);

fn long_in_play(waited: Duration, holding: bool) -> bool {
    !holding && waited >= LONG_WAIT
}

/// A stretch of time in which title threads waited for pipelines
/// ([`wait_for`]), from the first wait to the last one's end with less
/// than a second between waits.
struct Episode {
    began: Instant,
    frame: u64,
    /// Library loads and compiles so far when it began, and those made by
    /// title threads ([`MADE_HERE`]).
    made: u64,
    here: u64,
    waits: u64,
    longest: Duration,
    /// When the last wait ended (`None` while one is under way).
    ended: Option<Instant>,
    /// When it was last said while under way ([`tell_episode`]).
    told: Option<Instant>,
}

static EPISODE: Mutex<Option<Episode>> = Mutex::new(None);

/// Library loads and compiles so far.
fn made_so_far() -> u64 {
    super::blobs::MADE.load(Ordering::Relaxed) + super::blobs::LOADED.load(Ordering::Relaxed)
}

/// Episodes under a second, and their milliseconds (said in the
/// "host pipelines: all made" line).
static SHORT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` until it is made: on this thread if no worker has taken
/// it, else until the worker is done. The watchdog is fed meanwhile
/// ([`feeder`]).
///
/// A compute pipeline is made here too, not put at the front of the queue
/// for a worker: in one cold run a thread that waited hid the title's next
/// dispatch, so one pipeline was made at a time (240 compute
/// pipelines, one or two in flight, 7 of the 8 workers idle). With every
/// pipeline queued at creation ([`created`]) the workers are all busy, and
/// a pipeline put at the front waited for one of them to come free; made
/// here, the title's next need is a compiler of its own beside the
/// workers. (The budgeted waits leave compute to the workers: a compile
/// can take many seconds, and those waits can end.)
fn wait_for(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait until made");
    feeder();
    if IN_WAIT.fetch_add(1, Ordering::Relaxed) == 0 {
        let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
        match episode.as_mut() {
            Some(e) => e.ended = None,
            None => {
                *episode = Some(Episode {
                    began: Instant::now(),
                    frame,
                    made: made_so_far(),
                    here: MADE_HERE.load(Ordering::Relaxed),
                    waits: 0,
                    longest: Duration::ZERO,
                    ended: None,
                    told: None,
                })
            }
        }
    }
    let started = Instant::now();
    let made_here = if claim(p) {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineMake, frame);
        make_here(p);
        true
    } else {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineWait, frame);
        let (lock, done) = &DONE;
        let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut said = Duration::from_secs(60);
        while p.made.get().is_none() {
            held = done.wait_timeout(held, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            if started.elapsed() >= said {
                said *= 2;
                tracing::warn!(
                    s = started.elapsed().as_secs(),
                    being_made = waiting(),
                    shaders = ?p.shaders,
                    "pipeline: a draw or dispatch is still waiting for it"
                );
            }
        }
        false
    };
    let waited = started.elapsed();
    if long_in_play(waited, startup_active()) {
        // First 16 events, then powers of two: report only actionable
        // in-game waits, not the expected menu-time compilation hold.
        static SAID: AtomicU64 = AtomicU64::new(0);
        let nth = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if nth <= 16 || nth.is_power_of_two() {
            tracing::info!(
                ms = waited.as_millis() as u64,
                made_by_this_thread = made_here,
                compute = p.computes(),
                lasting = p.lasting(),
                shaders = ?p.shaders,
                nth,
                frame,
                pso = %p.key(),
                quad = p.base.is_some(),
                base_pso = p.base.as_ref().map(|base| base.key()),
                "pipeline: a draw or dispatch waited for its pipeline in play"
            );
        }
    }
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = episode.as_mut() {
        e.waits += 1;
        e.longest = e.longest.max(waited);
        if IN_WAIT.fetch_sub(1, Ordering::Relaxed) == 1 {
            e.ended = Some(Instant::now());
        }
    } else {
        IN_WAIT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Ends the episode if no wait is under way and the last ended a second
/// ago or more: said in a line if it took a second or more.
fn end_episode() {
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_ref() else { return };
    let Some(ended) = e.ended else { return };
    if IN_WAIT.load(Ordering::Relaxed) != 0 || ended.elapsed() < Duration::from_secs(1) {
        return;
    }
    let took = ended.duration_since(e.began);
    if took >= Duration::from_secs(1) {
        tracing::debug!(
            frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
            first_frame = e.frame,
            s = format_args!("{:.1}", took.as_secs_f64()),
            pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
            waits = e.waits,
            longest_s = format_args!("{:.1}", e.longest.as_secs_f64()),
            still_being_made = waiting(),
            "pipelines: title threads waited for pipelines being made"
        );
    } else {
        SHORT[0].fetch_add(1, Ordering::Relaxed);
        SHORT[1].fetch_add(took.as_millis() as u64, Ordering::Relaxed);
    }
    *episode = None;
}

/// Says an episode under way every 30 s (its end is said by
/// [`end_episode`]; in one run it never ended, and no single wait reached
/// the minute that [`wait_for`] warns at): how long so far, the pipelines
/// made meanwhile (by anyone: loaded or compiled), and who is making what.
fn tell_episode() {
    const EVERY: Duration = Duration::from_secs(30);
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_mut() else { return };
    if e.told.unwrap_or(e.began).elapsed() < EVERY {
        return;
    }
    e.told = Some(Instant::now());
    let workers = WORKERS.load(Ordering::Relaxed);
    let busy = BUSY.load(Ordering::Relaxed);
    tracing::debug!(
        s = e.began.elapsed().as_secs(),
        first_frame = e.frame,
        frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
        pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
        made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
        waits_ended = e.waits,
        title_threads_waiting = IN_WAIT.load(Ordering::Relaxed),
        title_threads_making = HERE_NOW.load(Ordering::Relaxed),
        workers_making = busy,
        workers_idle = workers.saturating_sub(busy),
        being_made = waiting(),
        "pipelines: title threads are waiting for pipelines being made (every 30 s while it lasts)"
    );
}

/// Starts, once, the thread that feeds the title's watchdog twice a second
/// while pipelines are queued or being made ([`WAITING`]) or a title thread
/// waits for one, or all the time ([`feeds_always`]) (its heartbeat changes,
/// as when the title advances: the watchdog ends the title after 30 seconds
/// without a change), and ends the wait episodes ([`end_episode`]).
///
/// While the queue is not empty, and not only while a title thread waits
/// in here: at its start the title maps its memory pool for some hundred
/// frames' worth of time without ending a frame, in no call of ours, and
/// that stretch grows with what the workers compile beside it (2.3 s with
/// every pipeline loaded from its blob in one run; with the blobs refused
/// and compiled anew, 88 s in another, and three more were ended by
/// the watchdog 30 s into it with no wait of ours under way).
fn feeder() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("larp-watchdog-feed".into()).spawn(|| {
            let mut fed = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let at = HEARTBEAT.load(Ordering::Relaxed);
                if at != 0
                    && (WAITING.load(Ordering::Relaxed) != 0
                        || IN_WAIT.load(Ordering::Relaxed) != 0
                        || AT_PHASES.load(Ordering::Relaxed)
                        || feeds_always())
                {
                    // SAFETY: the heartbeat of this build of the title
                    // (`larp_loader::watchdog_heartbeat`), an aligned
                    // 8-byte value in its mapped data; the title only
                    // stores times there and compares them.
                    unsafe { (*(at as *const AtomicU64)).fetch_add(1, Ordering::Relaxed) };
                    FEEDS.fetch_add(1, Ordering::Relaxed);
                    if !fed {
                        fed = true;
                        if feeds_always() {
                            tracing::info!("title's watchdog: fed for the whole run (GPU-based validation is on)");
                        } else {
                            tracing::info!("title's watchdog: fed while pipelines are being made");
                        }
                    }
                }
                end_episode();
                tell_episode();
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "title's watchdog: no thread to feed it");
        }
    });
}

/// Times the watchdog was fed ([`feeder`]).
static FEEDS: AtomicU64 = AtomicU64::new(0);

/// The waits past the frame's budget ([`wait_lasting`]) go only to work
/// the title asks for once (as first made they did not):
///
/// - Only in the frame a pipeline is first asked for. A program the title
///   runs every frame asks again in the next one and loses one frame's
///   output; one it runs once has no next frame. At world entry in one cold run
///   753 pipelines' lasting work and 562 others
///   were dropped in one frame; "made after drops" showed most of them
///   running every frame (CS_ComputeImposterTransform: 16,294 dispatches
///   dropped over 54 frames), and 15 of the 17 waits were lost, at
///   4 s a frame, until the 60 s the run had were gone.
/// - The pipeline waited for goes to the front of the queue: it waited
///   behind the 1,145 asked for before it, which a 4 s wait cannot outlast.
/// - In place of 60 s per run: waits bank a quarter of the time that
///   passes, up to this, so later once-work (a character baked as it
///   streams in) still finds some, and frames are held for no more than a
///   quarter of any long stretch.
const LASTING_BANK: Duration = Duration::from_secs(8);

/// Puts `p`, asked for and not taken by a worker yet, at the front of the queue.
fn bump(p: &Arc<Pending>) {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if p.queue_state.load(Ordering::Relaxed) == REQUESTED {
        // The entry further back is passed over once a worker has taken it.
        queue.requested.push_front(p.clone());
    }
}

/// A draw or dispatch keeps what it would write when its pipeline is still
/// being made:
///
/// - A graphics pipeline no worker has taken yet is made by the title's
///   thread that waits for it, within the frame's wait ([`wait`]), not
///   behind the queued ones. In one run the workers were
///   at the compute programs a change had made new (1,757 queued), and the
///   decoration bake's first draw (`PS_BakeDecorations`) waited
///   its 500 ms for one of them to come free and was dropped: its pipeline
///   was made 0.8 s after its first bind, the driver's part in 11 ms.
///   Graphics pipelines took a driver at most 2.1 s in those runs
///   (90% under 0.45 s); compute pipelines up to 14 s (90% under 2.6 s),
///   and are left to the workers.
/// - A draw or dispatch whose loss lasts ([`Pending::lasting`]) waits on
///   past the frame's wait ([`wait_lasting`]).
///
/// Takes `p` from the queue for the calling thread to make, if it is queued
/// and no worker has taken it ([`Queue::pop`] passes it over then); whether
/// it did.
fn claim(p: &Pending) -> bool {
    let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let state = p.queue_state.load(Ordering::Relaxed);
    if state != QUEUED && state != REQUESTED {
        return false;
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    true
}

/// Makes `p` on this thread ([`claim`]ed): counted as a worker counts it,
/// and the last one made says the queue ran out as a worker would (in one run
/// title threads made the last ones of world entry, and the "all
/// made" line after it never came).
fn make_here(p: &Pending) {
    HERE_NOW.fetch_add(1, Ordering::Relaxed);
    p.make();
    HERE_NOW.fetch_sub(1, Ordering::Relaxed);
    MADE_HERE.fetch_add(1, Ordering::Relaxed);
    finished(p);
}

/// Pipelines made by the title's threads that waited for them ([`claim`]).
static MADE_HERE: AtomicU64 = AtomicU64::new(0);
/// Title threads making a pipeline now ([`make_here`]), workers making one
/// now, and workers started ([`workers`]).
static HERE_NOW: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicU64 = AtomicU64::new(0);
static WORKERS: AtomicU64 = AtomicU64::new(0);

/// Pipelines being made now, by workers and by title threads.
pub(crate) fn making_now() -> u64 {
    BUSY.load(Ordering::Relaxed) + HERE_NOW.load(Ordering::Relaxed)
}

/// What all of a frame's waits past its budget may take ([`wait_lasting`]).
const LASTING_FRAME: Duration = Duration::from_secs(4);

/// Waits on for `p` after the frame's budget ([`wait`]) when what its draw
/// or dispatch writes would be lost for good: up to [`LASTING_FRAME`] for
/// all of a frame's such waits together, and what is banked
/// ([`LASTING_BANK`]), so no frame is held anywhere near the title's watchdog (about 30 s
/// without its main thread advancing, `larp-loader` `hooks`). A compute
/// pipeline is waited for, not made here: one can take a driver many
/// seconds, and a wait can end.
fn wait_lasting(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait past the frame's budget");
    /// The frame `frame_spent` is of; what was taken of it; what is
    /// banked ([`LASTING_BANK`]) and when that was last counted.
    struct Spent {
        frame: u64,
        frame_spent: Duration,
        bank: Option<(Duration, Instant)>,
    }
    static SPENT: Mutex<Spent> = Mutex::new(Spent {
        frame: u64::MAX,
        frame_spent: Duration::ZERO,
        bank: None,
    });
    let left = {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame != frame {
            (spent.frame, spent.frame_spent) = (frame, Duration::ZERO);
        }
        let now = Instant::now();
        let (banked, at) = spent.bank.unwrap_or((LASTING_BANK, now));
        let room = (banked + now.duration_since(at) / 4).min(LASTING_BANK);
        spent.bank = Some((room, now));
        let left = LASTING_FRAME.saturating_sub(spent.frame_spent).min(room);
        spent.frame_spent += left;
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = banked.saturating_sub(left);
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    if !p.computes() && claim(p) {
        make_here(p);
    } else {
        bump(p);
        until_made(p, left);
    }
    let waited = started.elapsed().min(left);
    {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame == frame {
            spent.frame_spent = spent.frame_spent.saturating_sub(left - waited);
        }
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = (*banked + (left - waited)).min(LASTING_BANK);
        }
    }
    let kept = p.made.get().is_some();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::debug!(
            frame,
            ms = waited.as_millis() as u64,
            kept,
            "pipeline: a draw or dispatch whose loss would last waited for it past the frame's budget (the first)"
        );
    });
    KEPT[usize::from(!kept)].fetch_add(1, Ordering::Relaxed);
    KEPT_MS.fetch_add(waited.as_millis() as u64, Ordering::Relaxed);
}

/// Waits past the frames' budgets ([`wait_lasting`]) that ended with the
/// pipeline made, and those that did not; and their milliseconds.
static KEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static KEPT_MS: AtomicU64 = AtomicU64::new(0);

/// Waits until `p` is made or `left` has passed.
fn until_made(p: &Pending, left: Duration) {
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The key of the quad mask variant of the pipeline with `key`.
fn quad_key(key: &str) -> String {
    blake3::hash(format!("{key} quad mask").as_bytes()).to_hex()[..32].to_owned()
}

/// Title pipelines by key: the title's creation of one the list named
/// gets the one queued or made already, and so does a second creation of
/// the same.
static SHARED: Mutex<Option<HashMap<String, Arc<Pending>>>> = Mutex::new(None);

/// The one pipeline with `p`'s key.
pub(crate) fn shared(p: Pending) -> Arc<Pending> {
    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    shared.get_or_insert_with(HashMap::new).entry(p.key.clone()).or_insert_with(|| Arc::new(p)).clone()
}

/// Hands `p` to the workers unless it is queued or made, or one of its
/// shaders is skipped (`LARP_SKIP_PIPELINES`).
fn queue(p: &Arc<Pending>) -> bool {
    // One made and released already has its blob: its first draw makes it,
    // unless the title created it during world loading; that one must be
    // materialized now and retained through its first world frames.
    if p.warmed.load(Ordering::Relaxed) && !p.world.load(Ordering::Relaxed) {
        return false;
    }
    if super::skipped_shader(&p.shaders).is_none() && !p.shaders.is_empty() {
        start(p, QUEUED)
    } else {
        false
    }
}

/// At the title's creation of a pipeline: the one with its key, queued for
/// the workers. The first creation starts the listed ones ([`listed`]).
pub(crate) fn created(p: Pending) -> Arc<Pending> {
    static LISTED: std::sync::Once = std::sync::Once::new();
    LISTED.call_once(listed);
    CREATED[usize::from(p.computes())].fetch_add(1, Ordering::Relaxed);
    let p = shared(p);
    if keep_world_load() && !p.computes() && in_world_load()
        && world_load_admits(&p)
    {
        p.world.store(true, Ordering::Relaxed);
    }
    queue(&p);
    p
}

/// Queues every pipeline the list of earlier runs names
/// (`super::created`), on a thread of its own, and starts the progress
/// ([`progress`]). The title creates its first pipelines in its first
/// seconds, before its menu; from then the workers have the whole set, the
/// second batch included, which the title itself creates only when its
/// world loads.
///
/// Prewarm quad mask variants ([`Pending::quad_of`]) only for pipeline
/// keys a previous draw requested. Many pipelines share render targets
/// with fading draws but never use the mask. A first request for a new
/// variant is handled by [`ready`], including its usual cache lookup.
fn listed() {
    HOLD.store(true, Ordering::Relaxed);
    let spawned = std::thread::Builder::new().name("larp-pipelines-listed".into()).spawn(|| {
        let began = Instant::now();
        let _ = super::manifest::load(false);
        let list = super::created::list();
        let mut stored = super::created::ListedShaders::load();
        let with_variant = super::created::quads();
        let [mut resolved, mut variants, mut without_shader] = [0u64; 3];
        for listed in &list {
            let shaders: Option<Vec<Arc<Shader>>> = listed
                .shaders
                .iter()
                .map(|(stage, hash)| stored.resolve(stage, hash))
                .collect();
            let Some(shaders) = shaders else {
                without_shader += 1;
                continue;
            };
            let p = shared(Pending::new(shaders, listed.graphics()));
            queue(&p);
            resolved += 1;
            if p.graphics.is_some() && with_variant.contains(p.key()) {
                queue(&shared(Pending::quad_of(&p)));
                variants += 1;
            }
        }
        tracing::info!(
            listed = list.len(),
            records_with_stored_shaders = resolved,
            quad_mask_variants = variants,
            without_a_stored_shader = without_shader,
            ms = began.elapsed().as_millis() as u64,
            "pipelines: those of the title's creations in earlier runs are queued"
        );
        PRELOAD_MISSING_SHADERS.store(without_shader, Ordering::Relaxed);
    LISTED_QUEUED.store(true, Ordering::Relaxed);
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread to queue the listed ones");
        LISTED_QUEUED.store(true, Ordering::Relaxed);
    }
    progress();
}

/// Whether [`listed`] has queued all it had.
static LISTED_QUEUED: AtomicBool = AtomicBool::new(false);


/// Whether world-load pipeline retention is enabled (default on).
fn keep_world_load() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_KEEP_WORLD_LOAD").map_or(true, |v| {
            !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
        });
        tracing::info!(on, "pipelines: keep pipelines created during world loading (LARP_KEEP_WORLD_LOAD)");
        on
    })
}

/// The render-phase wait is installed only for a verified title build.
static WORLD_LOAD_PHASES_HOOKED: AtomicBool = AtomicBool::new(false);
static WORLD_LOAD_PHASES_DONE: AtomicBool = AtomicBool::new(false);
static WORLD_LOAD_HOLD_ENDED_MS: AtomicU64 = AtomicU64::new(0);
static WORLD_LOAD_CAP: AtomicUsize = AtomicUsize::new(256);
static WORLD_LOAD_MARKED: AtomicU64 = AtomicU64::new(0);
static WORLD_LOAD_KEPT: AtomicU64 = AtomicU64::new(0);
static WORLD_LOAD_COMMIT_LOW: AtomicBool = AtomicBool::new(false);
static WORLD_LOAD_COMMIT_CHECKS: AtomicU64 = AtomicU64::new(0);
static WORLD_LOAD_MAKE_CHECKS: AtomicU64 = AtomicU64::new(0);

const WORLD_LOAD_WINDOW_MS: u64 = 600_000;
const WORLD_LOAD_FLOOR: usize = 256;
const WORLD_LOAD_TIERS: [(u64, usize); 2] = [(16 << 30, 1024), (8 << 30, 512)];
const WORLD_LOAD_COMMIT_CHECK_STRIDE: u64 = 16;

/// How many world-load graphics PSOs may be retained, according to free commit
/// headroom sampled when the menu hold ends. Unknown memory info uses the floor.
fn world_load_cap(headroom: Option<u64>) -> usize {
    headroom
        .and_then(|bytes| WORLD_LOAD_TIERS.iter().find(|(from, _)| bytes >= *from))
        .map_or(WORLD_LOAD_FLOOR, |(_, cap)| *cap)
}

/// Both Windows commit headroom (including pagefile) and free physical RAM
/// must support a retention tier. Unknown readings fall back to the floor.
fn world_load_cap_for(commit_headroom: Option<u64>, physical_available: Option<u64>) -> usize {
    world_load_cap(commit_headroom).min(world_load_cap(physical_available))
}

fn under_world_load_cap(marked: u64, cap: usize) -> bool {
    usize::try_from(marked).is_ok_and(|marked| marked < cap)
}

/// Atomic reservation: concurrent pipeline creation threads cannot pass the
/// cap together and keep more PSOs than the memory budget allows.
fn take_world_load_place(marked: &AtomicU64, cap: usize) -> bool {
    marked.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        under_world_load_cap(n, cap).then_some(n + 1)
    }).is_ok()
}

fn world_load_may_mark(marked: u64, cap: usize, commit_low: bool) -> bool {
    under_world_load_cap(marked, cap) && !commit_low
}

fn refresh_world_load_commit_guard() {
    let commit_low = left_to_commit().is_some_and(|left| left < COMMIT_LOW);
    let physical_low = available_physical_ram().is_some_and(|available| available < COMMIT_LOW);
    WORLD_LOAD_COMMIT_LOW.store(commit_low || physical_low, Ordering::Relaxed);
}

fn note_world_load_hold_ended() {
    if !keep_world_load() || std::env::var_os("LARP_PRELOAD").is_some_and(|v| v != "0") {
        return;
    }
    let headroom = left_to_commit();
    let physical = available_physical_ram();
    let cap = world_load_cap_for(headroom, physical);
    WORLD_LOAD_CAP.store(cap, Ordering::Relaxed);
    WORLD_LOAD_COMMIT_LOW.store(
        headroom.is_some_and(|bytes| bytes < COMMIT_LOW)
            || physical.is_some_and(|bytes| bytes < COMMIT_LOW),
        Ordering::Relaxed,
    );
    WORLD_LOAD_HOLD_ENDED_MS.store(crate::host::now_ms().max(1), Ordering::Release);
    tracing::info!(
        commit_headroom_mb = headroom.map(|bytes| bytes >> 20),
        physical_available_mb = physical.map(|bytes| bytes >> 20),
        world_load_cap = cap,
        "pipelines: world-load retention window opened"
    );
}

fn in_world_load() -> bool {
    let began = WORLD_LOAD_HOLD_ENDED_MS.load(Ordering::Acquire);
    WORLD_LOAD_PHASES_HOOKED.load(Ordering::Acquire)
        && !HOLD.load(Ordering::Relaxed)
        && !WORLD_LOAD_PHASES_DONE.load(Ordering::Acquire)
        && began != 0
        && crate::host::now_ms().saturating_sub(began) < WORLD_LOAD_WINDOW_MS
}

fn world_load_admits(p: &Pending) -> bool {
    if p.world.load(Ordering::Relaxed) || !in_world_load() {
        return p.world.load(Ordering::Relaxed);
    }
    let checks = WORLD_LOAD_COMMIT_CHECKS.fetch_add(1, Ordering::Relaxed);
    if checks.is_multiple_of(WORLD_LOAD_COMMIT_CHECK_STRIDE) {
        refresh_world_load_commit_guard();
    }
    let cap = WORLD_LOAD_CAP.load(Ordering::Relaxed);
    let marked = WORLD_LOAD_MARKED.load(Ordering::Relaxed);
    if !world_load_may_mark(marked, cap, WORLD_LOAD_COMMIT_LOW.load(Ordering::Relaxed))
        || !take_world_load_place(&WORLD_LOAD_MARKED, cap)
    {
        return false;
    }
    p.world.store(true, Ordering::Release);
    true
}

/// Refresh commit pressure occasionally while long-running world PSO builds
/// finish; no per-pipeline OS memory query is made on the hot creation path.
fn keep_world_pipeline() -> bool {
    let checks = WORLD_LOAD_MAKE_CHECKS.fetch_add(1, Ordering::Relaxed);
    if checks.is_multiple_of(WORLD_LOAD_COMMIT_CHECK_STRIDE) {
        refresh_world_load_commit_guard();
    }
    !WORLD_LOAD_COMMIT_LOW.load(Ordering::Relaxed)
}

/// Called only after the verified render-phase wait detour was installed.
pub(crate) fn render_phase_wait_installed() {
    WORLD_LOAD_PHASES_HOOKED.store(true, Ordering::Release);
}

/// Whether the title is kept at its menu ([`holding_input`]).
static HOLD: AtomicBool = AtomicBool::new(false);

/// Initial pipeline compilation remains active until the queue has
/// drained for [`HOLD_EMPTY`] with the listed pipelines queued. This state
/// controls the startup worker pool even when a verified render-phase hook
/// lets the first menu accept input before compilation finishes.
pub(super) fn startup_active() -> bool {
    HOLD.load(Ordering::Relaxed)
}

const HOLD_EMPTY: Duration = Duration::from_secs(3);

/// Whether the title stands in [`wait_until_all_made`] (its watchdog is
/// fed meanwhile, [`feeder`]).
static AT_PHASES: AtomicBool = AtomicBool::new(false);

/// Returns when no pipeline is queued or being made: called on the
/// title's thread where the title itself waits for all its pipeline jobs,
/// at the end of the routine that builds its render phases
/// (`frame_render_phases_create`).
/// That routine's constructors create the
/// title's second batch, some 23,500 pipelines, after the start is
/// pressed, and then wait with no limit for the console's compiles; here
/// a creation returns at once, so that wait is over at once and the world
/// started 23 s later with the batch still being made. In a run whose
/// list named the batch ([`listed`]) the queue is empty by then, and this
/// returns at once; in a first run the title stands on its loading screen
/// until the batch is made, the count at the top ([`progress`]).
pub fn wait_until_all_made() {
    let began = Instant::now();
    let drawn = hold_drawn();
    let counted = if drawn { &FIRST_WAITING } else { &WAITING };
    let waiting = counted.load(Ordering::Relaxed);
    feeder();
    AT_PHASES.store(true, Ordering::Relaxed);
    while (drawn && !LISTED_QUEUED.load(Ordering::Relaxed)) || counted.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    AT_PHASES.store(false, Ordering::Relaxed);
    WORLD_LOAD_PHASES_DONE.store(true, Ordering::Release);
    if WORLD_LOAD_HOLD_ENDED_MS.load(Ordering::Acquire) != 0 {
        tracing::info!(
            world_load_kept = WORLD_LOAD_KEPT.load(Ordering::Relaxed),
            world_load_marked = WORLD_LOAD_MARKED.load(Ordering::Relaxed),
            world_load_cap = WORLD_LOAD_CAP.load(Ordering::Relaxed),
            commit_low = WORLD_LOAD_COMMIT_LOW.load(Ordering::Relaxed),
            "pipelines: world-load retention finished; no further pipelines are marked to keep"
        );
    }
    tracing::info!(
        queued_at_its_start = waiting,
        ms = began.elapsed().as_millis() as u64,
        "pipelines: the title's render phases are built; its required pipeline lane is ready"
    );
}

/// Offline mode treats every recorded pipeline as warm-only: a manifest hit is
/// already compiled for gameplay, so it need not be materialized in this process.
static OFFLINE_PRELOAD: AtomicBool = AtomicBool::new(false);

/// Makes the pipeline catalog from an earlier title run without mapping or starting the title.
///
/// This is the same queue and PSO creation path used at the title's menu,
/// but it deliberately does not start the overlay/progress thread: there is
/// no title window and no input to hold. The process exits after the blobs
/// have reached disk, releasing the temporary shader translations and PSOs.
pub(crate) fn preload_recorded() -> Result<(), String> {
    let began = Instant::now();
    FINISHED.store(0, Ordering::Relaxed);
    PRELOAD_MISSING_SHADERS.store(0, Ordering::Relaxed);
    PRELOAD_DEFERRED_RAM.store(0, Ordering::Relaxed);
    PRELOAD_DEFERRED_GPU.store(0, Ordering::Relaxed);
    PRELOAD_SKIPPED_MANIFEST.store(0, Ordering::Relaxed);
    PRELOAD_SKIPPED_POLICY.store(0, Ordering::Relaxed);
    write_offline_progress("preparing", 0, began);
    if super::manifest::mode() != super::manifest::Mode::On {
        write_offline_progress("failed", 0, began);
        return Err(
            "Exhaustive offline preload requires LARP_WARM_MANIFEST=1 so completed batches can be skipped safely. Remove an override that sets it to off or verify, then retry.".to_owned(),
        );
    }
    super::manifest::load(true)
        .map_err(|error| format!("Could not prepare the offline pipeline manifest: {error}"))?;
    OFFLINE_PRELOAD.store(true, Ordering::Relaxed);
    tracing::info!(
        rebuilding_manifest = super::manifest::rebuilding(),
        "offline preload: manifest state ready"
    );
    let list = super::created::list();
    if list.is_empty() {
        write_offline_progress("failed", 0, began);
        return Err(
            "No recorded pipeline catalog was found. Start the game normally once and let LARP save created-pipelines.bin, then close it and run preload again.".to_owned(),
        );
    }
    let mut stored = super::created::ListedShaders::load();
    if stored.is_empty() {
        write_offline_progress("failed", 0, began);
        return Err(
            "The pipeline catalog exists, but created-shaders.bin is missing or empty. Run the game normally again so LARP can save the shader containers, then retry.".to_owned(),
        );
    }
    HOLD.store(true, Ordering::Relaxed);
    LISTED_QUEUED.store(false, Ordering::Relaxed);
    let with_variant = super::created::quads();
    let [mut resolved, mut variants, mut without_shader] = [0u64; 3];
    let mut scheduled = 0u64;
    // Workers start as soon as the first item is queued; include that work in
    // elapsed time so initial throughput and ETA do not start from a false zero.
    let compile_started = Instant::now();
    for listed in &list {
        let shaders: Option<Vec<Arc<Shader>>> = listed
            .shaders
            .iter()
            .map(|(stage, hash)| stored.resolve(stage, hash))
            .collect();
        let Some(shaders) = shaders else {
            without_shader += 1;
            continue;
        };
        let p = shared(Pending::new(shaders, listed.graphics()));
        if queue(&p) {
            scheduled += 1;
        }
        resolved += 1;
        if p.graphics.is_some() && with_variant.contains(p.key()) {
            let variant = shared(Pending::quad_of(&p));
            if queue(&variant) {
                variants += 1;
                scheduled += 1;
            }
        }
    }
    PRELOAD_MISSING_SHADERS.store(without_shader, Ordering::Relaxed);
    LISTED_QUEUED.store(true, Ordering::Relaxed);

    if resolved == 0 {
        end_hold();
        write_offline_progress("failed", 0, began);
        return Err(
            "The pipeline catalog was read, but none of its records had all required shader containers. Rebuild the catalog with a normal game run.".to_owned(),
        );
    }

    tracing::info!(
        listed = list.len(),
        queued = scheduled,
        records_with_stored_shaders = resolved,
        quad_mask_variants = variants,
        without_a_stored_shader = without_shader,
        ms = began.elapsed().as_millis() as u64,
        "offline preload: recorded pipelines queued; the game executable was not loaded"
    );

    // Count only unique items actually inserted into the worker queue.
    // Duplicate catalogue records share one Pending and therefore one unit of work.
    let total = scheduled;
    let mut last_report = Instant::now();
    write_offline_progress("compiling", total, compile_started);
    while WAITING.load(Ordering::Relaxed) > 0 {
        if last_report.elapsed() >= Duration::from_secs(1) {
            write_offline_progress("compiling", total, compile_started);
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    end_hold();
    write_offline_progress("saving", total, compile_started);
    tracing::info!(
        queued_at_start = total,
        ms = compile_started.elapsed().as_millis() as u64,
        "offline preload: all recorded pipelines processed"
    );

    // Each newly made PSO hands its driver blob to the separate writer.
    // Wait for that writer before this short-lived process exits.
    let flush_limit = Duration::from_secs(
        std::env::var("LARP_PRELOAD_FLUSH_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(PRELOAD_FLUSH_S),
    );
    let flush_started = Instant::now();
    last_report = Instant::now();
    while !flushed(super::blobs::queued_writes(), flush_started.elapsed(), flush_limit) {
        if last_report.elapsed() >= Duration::from_secs(1) {
            write_offline_progress("saving", total, compile_started);
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let not_written = super::blobs::queued_writes();
    if not_written == 0 {
        if let Some(result) = super::manifest::flush() {
            result.map_err(|error| {
                format!("Could not persist the offline warm manifest for the next batch: {error}")
            })?;
        }
    }
    tracing::info!(
        blobs_not_written = not_written,
        ms = flush_started.elapsed().as_millis() as u64,
        "offline preload: pipeline blob writer finished"
    );
    // The compute-only D3D12 library is the fast-load cache consumed by the
    // game process. Persist it before this bounded preload child exits.
    if let Err(error) = super::blobs::flush_compute_library() {
        write_offline_progress("failed", total, compile_started);
        return Err(format!(
            "Could not persist the native compute pipeline library: {error}"
        ));
    }

    if without_shader > 0 {
        write_offline_progress("failed", total, compile_started);
        return Err(format!(
            "{without_shader} recorded pipelines referred to shader containers that are missing from created-shaders.bin. The available pipelines were processed, but the catalog needs rebuilding with a normal game run."
        ));
    }
    if not_written > 0 {
        write_offline_progress("failed", total, compile_started);
        return Err(format!(
            "{not_written} pipeline blobs were still waiting to be written after {flush_limit:?}. Increase LARP_PRELOAD_FLUSH_S and run preload again."
        ));
    }
    let deferred_ram = PRELOAD_DEFERRED_RAM.load(Ordering::Relaxed);
    let deferred_gpu = PRELOAD_DEFERRED_GPU.load(Ordering::Relaxed);
    let deferred = deferred_ram.saturating_add(deferred_gpu);
    let manifest_cached = PRELOAD_SKIPPED_MANIFEST.load(Ordering::Relaxed);
    let policy_excluded = PRELOAD_SKIPPED_POLICY.load(Ordering::Relaxed);
    let created = super::blobs::MADE.load(Ordering::Relaxed);
    let loaded = super::blobs::LOADED.load(Ordering::Relaxed);
    let cached = super::blobs::PASSED_OVER.load(Ordering::Relaxed);
    let library_cached = super::blobs::compute_library_loaded_count();
    let true_failures = preload_failed_count(
        FINISHED.load(Ordering::Relaxed),
        created,
        loaded,
        library_cached,
        cached,
        deferred_ram,
        deferred_gpu,
        manifest_cached,
        policy_excluded,
        PRELOAD_MISSING_SHADERS.load(Ordering::Relaxed),
    );
    if deferred == 0 && true_failures == 0 {
        super::manifest::finish_rebuild()
            .map_err(|error| format!("Could not finish the offline pipeline manifest rebuild: {error}"))?;
    }
    let final_phase = if deferred > 0 || policy_excluded > 0 || true_failures > 0 {
        "completed_partial"
    } else {
        "completed"
    };
    write_offline_progress(final_phase, total, compile_started);
    Ok(())
}

/// Writes a small live status file for the standalone launcher and emits
/// the same counters to the console log. Deferred and policy-excluded items
/// are accounted separately from genuine pipeline creation failures.
fn preload_failed_count(
    processed: u64,
    created: u64,
    loaded: u64,
    library_cached: u64,
    cached: u64,
    deferred_ram: u64,
    deferred_gpu: u64,
    manifest_cached: u64,
    skipped_policy: u64,
    missing_shaders: u64,
) -> u64 {
    processed
        .saturating_sub(
            created
                .saturating_add(loaded)
                .saturating_add(library_cached)
                .saturating_add(cached)
                .saturating_add(deferred_ram)
                .saturating_add(deferred_gpu)
                .saturating_add(manifest_cached)
                .saturating_add(skipped_policy),
        )
        .saturating_add(missing_shaders)
}

fn write_offline_progress(phase: &str, total: u64, started: Instant) {
    let processed = FINISHED.load(Ordering::Relaxed);
    let remaining = total.saturating_sub(processed);
    let created = super::blobs::MADE.load(Ordering::Relaxed);
    let loaded = super::blobs::LOADED.load(Ordering::Relaxed);
    let library_cached = super::blobs::compute_library_loaded_count();
    let cached = super::blobs::PASSED_OVER.load(Ordering::Relaxed);
    let missing_shaders = PRELOAD_MISSING_SHADERS.load(Ordering::Relaxed);
    let deferred_ram = PRELOAD_DEFERRED_RAM.load(Ordering::Relaxed);
    let deferred_gpu = PRELOAD_DEFERRED_GPU.load(Ordering::Relaxed);
    let manifest_cached = PRELOAD_SKIPPED_MANIFEST.load(Ordering::Relaxed);
    let skipped_policy = PRELOAD_SKIPPED_POLICY.load(Ordering::Relaxed);
    let failed = preload_failed_count(
        processed, created, loaded, library_cached, cached, deferred_ram, deferred_gpu,
        manifest_cached, skipped_policy, missing_shaders,
    );
    let pending_writes = super::blobs::queued_writes();
    let elapsed = started.elapsed();
    let rate = if elapsed.as_secs_f64() > 0.0 {
        processed as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    let eta_s = if rate > 0.0 {
        (remaining as f64 / rate).ceil() as i64
    } else {
        -1
    };

    tracing::info!(
        phase,
        processed,
        total,
        remaining,
        pipelines_per_second = rate,
        eta_s,
        created,
        loaded_with_blob = loaded,
        loaded_from_compute_library = library_cached,
        skipped_with_cached_blob = cached,
        deferred_for_system_memory = deferred_ram,
        deferred_for_gpu_memory = deferred_gpu,
        skipped_with_manifest_cache = manifest_cached,
        skipped_by_policy = skipped_policy,
        missing_shader_containers = missing_shaders,
        failed,
        pending_blob_writes = pending_writes,
        "offline preload: progress"
    );

    let Some(raw_path) = std::env::var_os("LARP_PRELOAD_PROGRESS_FILE") else {
        return;
    };
    let path = std::path::PathBuf::from(raw_path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let contents = format!(
        "phase={phase}\nprocessed={processed}\ntotal={total}\nremaining={remaining}\nrate_pps={rate:.2}\neta_s={eta_s}\ncreated={created}\nloaded={loaded}\nlibrary_cached={library_cached}\ncached={cached}\ndeferred_ram={deferred_ram}\ndeferred_gpu={deferred_gpu}\nmanifest_cached={manifest_cached}\nskipped_policy={skipped_policy}\nfailed={failed}\npending_writes={pending_writes}\nmissing_shaders={missing_shaders}\nelapsed_ms={}\n",
        elapsed.as_millis()
    );
    let temporary = path.with_extension("tmp");
    if std::fs::write(&temporary, contents).is_ok() {
        // Windows rename does not replace an existing destination. The
        // launcher tolerates the brief gap between remove and rename.
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        let _ = std::fs::rename(&temporary, &path);
    }
}

/// Pipeline records without all their shader containers in the offline catalog.
static PRELOAD_MISSING_SHADERS: AtomicU64 = AtomicU64::new(0);

/// Pipelines made of those ever queued (by workers and by title threads).
static FINISHED: AtomicU64 = AtomicU64::new(0);

/// Of WAITING/FINISHED: work in the first lane of a drawn hold.
static FIRST_WAITING: AtomicU64 = AtomicU64::new(0);
static FIRST_FINISHED: AtomicU64 = AtomicU64::new(0);

/// One left the queue made.
fn finished(p: &Pending) {
    FINISHED.fetch_add(1, Ordering::Relaxed);
    if p.first.swap(false, Ordering::Relaxed) {
        FIRST_FINISHED.fetch_add(1, Ordering::Relaxed);
        FIRST_WAITING.fetch_sub(1, Ordering::Relaxed);
    }
    if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
        say_drained();
    }
}

/// Starts the thread that shows the queue's progress across the top of
/// the picture while pipelines are being made, a bar and "made / of" for
/// the batch since the queue was last empty (while the title is held, and
/// later for a batch of [`SHOWN_FROM`] or more), and that ends the hold.
fn progress() {
    /// A batch smaller than this after the hold is not shown: a handful
    /// made in play would flash the bar.
    const SHOWN_FROM: u64 = 10;
    let drawn = hold_drawn();
    let (counted, done) = if drawn { (&FIRST_WAITING, &FIRST_FINISHED) } else { (&WAITING, &FINISHED) };
    let spawned = std::thread::Builder::new().name("larp-pipelines-progress".into()).spawn(move || {
        // What was finished when the counted lane began, and since when it is empty.
        let mut batch_from = if drawn { 0 } else { done.load(Ordering::Relaxed) };
        let mut batch_made_from = super::blobs::MADE.load(Ordering::Relaxed);
        let mut batch_loaded_from = super::blobs::LOADED.load(Ordering::Relaxed);
        let mut empty_since: Option<Instant> = None;
        let mut shown: Option<(u64, u64, bool)> = None;
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let waiting = counted.load(Ordering::Relaxed);
            let made = done.load(Ordering::Relaxed).saturating_sub(batch_from);
            let of = made + waiting;
            let compiled = super::blobs::MADE.load(Ordering::Relaxed).saturating_sub(batch_made_from);
            let loaded = super::blobs::LOADED.load(Ordering::Relaxed).saturating_sub(batch_loaded_from);
            let loading_cache = loaded > 0 && loaded >= compiled;
            let hold = HOLD.load(Ordering::Relaxed);
            if waiting == 0 {
                let since = *empty_since.get_or_insert_with(Instant::now);
                if hold && LISTED_QUEUED.load(Ordering::Relaxed) && since.elapsed() >= HOLD_EMPTY {
                    end_hold();
                    if drawn {
                        tracing::info!(
                            made,
                            still_making_in_background = WAITING.load(Ordering::Relaxed),
                            loaded_with_blob = super::blobs::LOADED.load(Ordering::Relaxed),
                            skipped_with_blob = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
                            created_without_blob = super::blobs::MADE.load(Ordering::Relaxed),
                            "pipelines: previously drawn and dispatched are ready; the title gets its input"
                        );
                    } else {
                        tracing::info!(
                            made,
                            loaded_with_blob = super::blobs::LOADED.load(Ordering::Relaxed),
                            skipped_with_blob = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
                            created_without_blob = super::blobs::MADE.load(Ordering::Relaxed),
                            "pipelines: every queued one is made, the title gets its input"
                        );
                    }
                    if std::env::var_os("LARP_PRELOAD").is_some_and(|v| v != "0") {
                        preload_done(made);
                    }
                }
                if !HOLD.load(Ordering::Relaxed) {
                    batch_from = done.load(Ordering::Relaxed);
                    batch_made_from = super::blobs::MADE.load(Ordering::Relaxed);
                    batch_loaded_from = super::blobs::LOADED.load(Ordering::Relaxed);
                    if shown.take().is_some() {
                        crate::overlay::hide_top();
                    }
                    continue;
                }
            } else {
                empty_since = None;
            }
            if (hold || of >= SHOWN_FROM) && shown != Some((made, of, loading_cache)) {
                shown = Some((made, of, loading_cache));
                crate::overlay::show_at_top(progress_panel(made, of, loading_cache));
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread for their progress, the title is not held at its menu");
        end_hold();
    }
}

/// The progress panel: the count, and a bar under it.
fn progress_panel(made: u64, of: u64, loading_cache: bool) -> crate::overlay::Panel {
    use crate::overlay::{Band, Panel, Row, Span, Tone};
    const COLUMNS: u16 = 40;
    let key = if loading_cache { "overlay.loading_pipelines" } else { "overlay.compiling_pipelines" };
    let title = larp_core::i18n::text(key);
    let count = format!("{made} / {of}");
    let count_w = larp_core::i18n::display_width(&count) as u16;
    let filled = if of == 0 { u16::MAX } else { (made * u64::from(u16::MAX) / of) as u16 };
    Panel {
        columns: COLUMNS,
        rows: vec![
            Row {
                band: Band::Plain,
                spans: vec![
                    Span { column: 0, text: title.into(), tone: Tone::Text },
                    Span { column: COLUMNS.saturating_sub(count_w), text: count, tone: Tone::Value },
                ],
            },
            Row { band: Band::Meter { parts: vec![(filled, [120, 170, 255])], mark: None, thick: 4 }, spans: Vec::new() },
        ],
    }
}

/// Title pipelines created (with shaders): graphics and mesh, compute.
static CREATED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` while frame `frame` has budget left ([`WAIT_BUDGET`]).
///
/// The frame's budget is one for all threads together: a thread that
/// waits takes what is left of it and gives back what it did not use.
/// Counted only when a wait had ended, the budget was one per thread: each
/// of the title's five recording threads began its first wait of a frame
/// with nothing counted yet and waited the whole half second, 2.5 s of
/// waiting in every frame in which pipelines were being made (several runs:
/// "2504 ms waiting for pipelines" in each such frame).
fn run_with_frame_budget(
    spent_lock: &Mutex<(u64, Duration)>,
    budget: Duration,
    frame: u64,
    f: impl FnOnce(Duration),
) {
    let left = {
        let mut spent = spent_lock.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = budget.saturating_sub(spent.1);
        spent.1 += left;
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    f(left);
    let waited = started.elapsed().min(left);
    {
        let mut spent = spent_lock.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            spent.1 = spent.1.saturating_sub(left - waited);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

fn wait(p: &Pending, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait in the frame's budget");
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now).
    static SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));
    run_with_frame_budget(&SPENT, WAIT_BUDGET, frame, |left| {
        // (A graphics pipeline takes a driver well under the budget mostly;
        // one made here can take longer, and the frame's budget is spent then.)
        if !p.computes() && claim(p) {
            make_here(p);
        } else {
            until_made(p, left);
        }
    });
}

/// Waits up to `budget` per title frame (shared across all threads) for a
/// worker to finish `p`, never calling `make_here()` on the title thread.
fn wait_budgeted(p: &Pending, frame: u64, budget: Duration) {
    let _zone = larp_tracy::zone!("pipeline: budgeted worker wait");
    static SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));
    run_with_frame_budget(&SPENT, budget, frame, |left| {
        until_made(p, left);
    });
}

/// Where a pipeline stands with the makers.
const NOT_QUEUED: u8 = 0;
/// Listed, or created by the title, and asked for by nothing yet.
const QUEUED: u8 = 1;
/// A draw or dispatch asks for it now ([`ready`]): ahead of the queued.
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

struct Queue {
    /// Pipelines whose previous run drew or dispatched with them.
    first: VecDeque<Arc<Pending>>,
    /// Compute pipelines not in the first lane, made ahead of graphics.
    compute_queued: VecDeque<Arc<Pending>>,
    queued: VecDeque<Arc<Pending>>,
    requested: VecDeque<Arc<Pending>>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            first: VecDeque::new(),
            compute_queued: VecDeque::new(),
            queued: VecDeque::new(),
            requested: VecDeque::new(),
        }
    }

    /// Queues a pipeline, or puts a queued one among those asked for.
    /// Returns whether it is new to all work and whether it joined the first lane.
    fn push(&mut self, p: &Arc<Pending>, priority: u8, first: bool) -> Option<(bool, bool)> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        let first_new = first && !p.first.swap(true, Ordering::Relaxed);
        if prev >= priority || (priority == QUEUED && p.warmed.load(Ordering::Relaxed)) {
            // A background catalog request may have passed start()'s fast
            // check just before a worker warmed and released this pipeline.
            // Recheck under QUEUE's lock so it cannot enqueue a duplicate;
            // REQUESTED first-draw work must still be allowed through.
            // If a queued item is newly promoted, leave its old normal-lane
            // entry stale and add a first-lane entry; pop() rejects the old
            // one by queue_state after the first-lane copy is claimed.
            if first_new && prev == QUEUED {
                self.first.push_back(p.clone());
            }
            return first_new.then_some((false, true));
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if p.first.load(Ordering::Relaxed) {
            self.first.push_back(p.clone());
        } else if p.computes() {
            self.compute_queued.push_back(p.clone());
        } else {
            self.queued.push_back(p.clone());
        }
        Some((prev == NOT_QUEUED, first_new))
    }

    /// Claims only a pipeline explicitly requested by a draw or dispatch.
    /// Workers above the background in-world cap use this lane so they can
    /// unblock a visible frame without draining the whole preload queue.
    fn pop_requested(&mut self) -> Option<Arc<Pending>> {
        let p = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED)?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    fn pop(&mut self) -> Option<Arc<Pending>> {
        let requested = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED);
        // Do not pop the first-lane entry until we know there is no requested
        // work: evaluating this iterator eagerly would remove and lose it
        // even when a requested pipeline is returned first.
        let p = requested
            .or_else(|| {
                std::iter::from_fn(|| self.first.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == QUEUED)
            })
            .or_else(|| {
                std::iter::from_fn(|| self.compute_queued.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == QUEUED)
            })
            .or_else(|| {
                std::iter::from_fn(|| self.queued.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == QUEUED)
            })?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}
static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Queues `p`, or puts it ahead of the queued for a draw that asks. Queue
/// changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) -> bool {
    // A draw/dispatch requested during the hold is first-lane work as well:
    // it must not be stranded behind the background catalog.
    let first = hold_drawn() && (priority == REQUESTED || p.first_lane());
    if priority != REQUESTED
        && p.queue_state.load(Ordering::Relaxed) >= priority
        && !(first && !p.first.load(Ordering::Relaxed))
    {
        return false;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return false;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((new, first_new)) = queue.push(p, priority, first) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        if first_new {
            FIRST_WAITING.fetch_add(1, Ordering::Relaxed);
        }
        AVAILABLE.notify_one();
        return new;
    }
    false
}

/// A worker checks its hold role while holding the queue lock. The hold
/// transition takes the same lock before waking sleepers, so an extra worker
/// cannot miss the transition and claim one more in-game pipeline.
/// Bulk compilation is allowed to use the full worker pool while input is
/// held, render phases are being built, or an offline catalog is rehydrated.
fn bulk_building() -> bool {
    HOLD.load(Ordering::Relaxed)
        || AT_PHASES.load(Ordering::Relaxed)
        || OFFLINE_PRELOAD.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerLane {
    All,
    RequestedOnly,
    Wait,
}

fn worker_lane(worker: usize, background_cap: usize, requested_cap: usize, bulk: bool) -> WorkerLane {
    if bulk || worker < background_cap {
        WorkerLane::All
    } else if worker < requested_cap {
        WorkerLane::RequestedOnly
    } else {
        WorkerLane::Wait
    }
}

/// The background worker cap during gameplay, based on measured CPU compute
/// rather than the number of logical processors alone.
fn in_world_worker_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        let default = larp_core::cpu::tuning().in_world;
        let cap = std::env::var("LARP_IN_WORLD_PIPELINE_WORKERS")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map(|value| value.max(1))
            .unwrap_or(default);
        tracing::info!(in_world_cap = cap, logical, "host pipeline workers: in-world concurrency cap");
        cap
    })
}

/// Extra workers may drain requested pipelines, but never background preloads.
fn in_world_requested_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        larp_core::cpu::tuning().in_world_requested.max(in_world_worker_cap())
    })
}

fn next(hold_role: Option<(usize, usize)>) -> Option<Arc<Pending>> {
    crate::driver_threads::sync(bulk_building());
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let cap = in_world_worker_cap();
    let requested_cap = in_world_requested_cap();
    // A replacement worker spawned after a compiler crash is reserved for
    // requested work in play; it joins the full pool during bulk startup.
    let worker = hold_role.map_or_else(
        || requested_cap.saturating_sub(1),
        |(index, _)| index,
    );
    loop {
        if hold_role.is_some_and(|(index, steady)| leaves(index, steady, startup_active())) {
            return None;
        }
        let popped = match worker_lane(worker, cap, requested_cap, bulk_building()) {
            WorkerLane::All => queue.pop(),
            WorkerLane::RequestedOnly => queue.pop_requested(),
            WorkerLane::Wait => None,
        };
        if let Some(p) = popped {
            return Some(p);
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

fn end_hold() {
    {
        let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        HOLD.store(false, Ordering::Relaxed);
        AVAILABLE.notify_all();
    }
    note_world_load_hold_ended();
}

/// How many workers make pipelines: three quarters of the logical
/// processors, 2 to 24. A worker is busy for the whole of a compile (the
/// driver's compiler runs on the calling thread), and the whole set is
/// made while the title stands at its menu ([`holding_input`]), where it
/// has little to do itself. On a 32-thread PC (16 cores) the
/// driver's compiles run side by side, at a cost each: the 176 compute
/// pipelines over 0.2 s that one run made one or two at a time took 344 s
/// there, 427 s with eight in flight (1.24 times as long each)
/// and 710 s with 24 (an offline warm of that time on an empty cache, our
/// translation on the same threads, 2.06 times): 8 / 1.24 = 6.5 and
/// 24 / 2.06 = 11.7 compiles' worth at once. Offline, 32 threads made the
/// 83,579 listed pipelines anew in 253 s.
///
/// Fewer on a PC with less memory ([`default_workers_for`]), and more
/// while the title is held at its menu ([`hold_workers_for`]): the second
/// count, of which those past the first leave when the hold ends.
/// LARP_PRELOAD_THREADS (or legacy LARP_PRELOAD_CPU) requests one count
/// for both pools (low, medium, high, max or a number). The request never
/// bypasses installed/free-RAM or AMD compiler safety caps.
/// Keep a fixed 2 GiB physical-RAM reserve, then budget 768 MiB per
/// concurrent pipeline compiler. This matches the measured 400–600 MiB
/// working set with a margin, while allowing a fifth worker on a 16 GiB PC
/// when at least about 5.75 GiB is free at startup.
const PHYS_RESERVE: u64 = 2 << 30;
const PHYS_PER_WORKER: u64 = 3 << 28;

/// Fit the worker pool to currently free physical RAM. Keep at least one
/// compiler moving, but never raise the requested counts to meet that floor.
fn fit_to_free_ram(counts: (usize, usize), available: Option<u64>) -> (usize, usize) {
    let (steady, while_held) = counts;
    let Some(available) = available else {
        return counts;
    };
    let usable = available.saturating_sub(PHYS_RESERVE);
    let cap = usize::try_from(usable / PHYS_PER_WORKER)
        .unwrap_or(usize::MAX)
        .max(1);
    (steady.min(cap), while_held.min(cap))
}

/// Apply hard installed-RAM, free-RAM and AMD compiler-concurrency limits to
/// both automatic and explicit worker requests.
fn safe_worker_counts(
    counts: (usize, usize),
    _logical: usize,
    ram_gib: Option<u64>,
    available: Option<u64>,
    amd: bool,
) -> (usize, usize) {
    let installed_cap = memory_cap(ram_gib);
    let mut safe = (counts.0.min(installed_cap), counts.1.min(installed_cap));
    if amd {
        // Keep the driver's hard safety ceiling, but let additional workers
        // stay parked in REQUESTED_ONLY during gameplay. The background cap
        // is applied by next(), not by shrinking the worker pool itself.
        safe.0 = safe.0.min(8);
        safe.1 = safe.1.min(8);
    }
    fit_to_free_ram(safe, available)
}

/// Available physical RAM in bytes, or none when Windows cannot report it.
fn available_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut memory = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: dwLength is set to the exact structure size.
    (unsafe { GlobalMemoryStatusEx(&mut memory) } != 0).then_some(memory.ullAvailPhys)
}

/// Windows' remaining system commit, including the page file. Pipeline compiler
/// workers can each commit several hundred MiB; checking this before taking a
/// queued job avoids holding a job while waiting for commit headroom.
fn left_to_commit() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: GlobalMemoryStatusEx fills the correctly sized structure.
    (unsafe { GlobalMemoryStatusEx(&mut memory) } != 0).then_some(memory.ullAvailPageFile)
}

/// Keep two workers moving; once the low watermark is crossed, use hysteresis
/// and wait for more commit headroom before allowing the remaining workers back.
const COMMIT_LOW: u64 = 4 << 30;
const COMMIT_ENOUGH: u64 = 6 << 30;
const COMMIT_EVERY: u64 = 16;

fn waits_for_commit(waiting: bool, left: u64) -> bool {
    left < if waiting { COMMIT_ENOUGH } else { COMMIT_LOW }
}

fn wait_for_commit(worker: usize) {
    static ASKED: AtomicU64 = AtomicU64::new(0);
    static WAITING: AtomicBool = AtomicBool::new(false);
    static SAID: AtomicBool = AtomicBool::new(false);
    if worker < 2 || !HOLD.load(Ordering::Relaxed) {
        return;
    }
    let waiting = WAITING.load(Ordering::Relaxed);
    if !waiting && !ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(COMMIT_EVERY) {
        return;
    }
    let Some(mut left) = left_to_commit() else { return };
    if !waits_for_commit(waiting, left) {
        return;
    }
    WAITING.store(true, Ordering::Relaxed);
    if !SAID.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            left_mb = left >> 20,
            "host pipeline workers: low commit headroom; workers after the first two wait until {} MiB are available again",
            COMMIT_ENOUGH >> 20
        );
    }
    while waits_for_commit(true, left) && HOLD.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        match left_to_commit() {
            Some(now) => left = now,
            None => break,
        }
    }
    WAITING.store(false, Ordering::Relaxed);
}

fn worker_count() -> (usize, usize) {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    let ram_gib = total_ram_gib();
    let env_val = std::env::var("LARP_PIPELINE_WORKERS")
        .or_else(|_| std::env::var("LARP_PRELOAD_THREADS"))
        .or_else(|_| std::env::var("LARP_PRELOAD_CPU"))
        .ok();
    let asked = match env_val.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => Some((logical / 4).max(1)),
        Some("medium" | "med") => Some((logical / 2).max(2)),
        Some("high") => Some((logical * 3 / 4).clamp(2, 24)),
        Some("max" | "full") => Some(logical.clamp(2, 32)),
        Some(n) => n.parse::<usize>().ok().map(|v| v.clamp(1, 32)),
        None => None,
    };
    let (mut workers, mut while_held) = match asked {
        Some(n) => (n, n),
        None => {
            let cpu = larp_core::cpu::tuning();
            (default_workers_for(&cpu, ram_gib), hold_workers_for(&cpu, ram_gib))
        }
    };
    // AMD's compiler can crash under broad parallel compile load. The hard
    // AMD and memory limits below apply to automatic and explicit requests.
    let before = (workers, while_held);
    let available = available_physical_ram();
    let amd = amd_host();
    (workers, while_held) = safe_worker_counts(before, logical, ram_gib, available, amd);
    if before != (workers, while_held) {
        tracing::warn!(
            requested = ?asked,
            before_steady = before.0,
            before_held = before.1,
            installed_ram_cap = memory_cap(ram_gib),
            physical_available_mb = ?available.map(|bytes| bytes >> 20),
            physical_reserve_mb = PHYS_RESERVE >> 20,
            per_worker_budget_mb = PHYS_PER_WORKER >> 20,
            amd,
            workers,
            while_held,
            "host pipeline worker request clamped by installed/free RAM and AMD safety limits"
        );
    }
    tracing::info!(
        workers,
        while_held,
        logical,
        ram_gib = ?ram_gib,
        physical_available_mb = ?available.map(|bytes| bytes >> 20),
        physical_reserve_mb = PHYS_RESERVE >> 20,
        per_worker_budget_mb = PHYS_PER_WORKER >> 20,
        "host pipeline workers: started"
    );
    (workers, while_held)
}

/// Installed physical RAM in GiB (rounded down), or `None` if unavailable.
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `dwLength` is initialized to the struct's exact size.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 && mem.ullTotalPhys > 0 {
        Some(mem.ullTotalPhys >> 30)
    } else {
        None
    }
}

/// Default pipeline compiler worker count: scaled to CPU threads AND capped by
/// physical RAM so concurrent D3D12 driver compiles (~400–600 MB working set each)
/// do not exhaust system memory or thrash the pagefile on 16–32 GiB PCs.
///
/// Measured on 12 threads with 32 GiB, the whole set made anew (83,961
/// pipelines, the driver's own cache empty): 8 workers 2,104 s and 9.9 GB
/// private at most, 9 workers 1,854 s and 9.5 GB, 12 workers 1,723 s and
/// 11.5 GB with 13 GB of the PC's memory still free.
fn default_workers_for(cpu: &larp_core::cpu::Tuning, ram_gib: Option<u64>) -> usize {
    cpu.compile_steady.min(memory_cap(ram_gib)).max(2)
}

/// The most workers a PC's memory lets compile at once.
fn memory_cap(ram_gib: Option<u64>) -> usize {
    // (A PC sold with n GiB reports a little under it: 31 for 32.)
    match ram_gib {
        Some(gb) if gb <= 16 => 5,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

/// How many workers make pipelines while the title is held at its menu
/// ([`holding_input`]): one for each logical processor, up to 24 and to what
/// the memory lets ([`memory_cap`]). The title draws its menu and nothing
/// else then, and the workers stay below its threads' priority.
fn hold_workers_for(cpu: &larp_core::cpu::Tuning, ram_gib: Option<u64>) -> usize {
    cpu.compile_burst.min(memory_cap(ram_gib)).max(default_workers_for(cpu, ram_gib))
}

/// Whether worker `index` leaves: one of those only the hold has
/// ([`hold_workers_for`]), once the hold is over.
fn leaves(index: usize, steady: usize, holding: bool) -> bool {
    index >= steady && !holding
}

/// The pipeline workers' stack size, if not the default (2 MiB).
///
/// The host driver compiles on these threads: under Wine, vkd3d-proton's
/// DXIL to SPIR-V translation recurses deep enough to pass 2 MiB on some of
/// the title's programs (taken from the Darner fork, `0a7cc751e`).
/// `LARP_WORKER_STACK_MB=<n>` sets it (`0`: the default); unset, 64 MiB
/// under Wine, the default elsewhere. Reserved, not committed: it costs
/// address space, not memory.
fn worker_stack() -> Option<usize> {
    let mb = std::env::var("LARP_WORKER_STACK_MB").ok().and_then(|v| v.trim().parse::<usize>().ok());
    match mb {
        Some(0) => None,
        Some(mb) => Some(mb.min(1024) << 20),
        None => crate::host::on_wine().then_some(64 << 20),
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        guard_start();
        let mut running = false;
        let (steady, while_held) = worker_count();
        for index in 0..while_held {
            running |= spawn_worker_slot(Some((index, steady)));
        }
        running
    })
}

/// Starts one pipeline worker. A worker crashed inside the AMD compiler
/// never returns; the guard watcher replaces it with a worker in a new slot.
fn spawn_worker() -> bool {
    spawn_worker_slot(None)
}

fn spawn_worker_slot(hold_role: Option<(usize, usize)>) -> bool {
    let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
    if slot >= MAX_SLOTS {
        tracing::error!(slot, "pipeline compiler guard: worker-slot limit reached");
        return false;
    }
    let mut builder = std::thread::Builder::new().name(format!("larp-pipelines-{slot}"));
    if let Some(stack) = worker_stack() {
        builder = builder.stack_size(stack);
    }
    let spawned = builder.spawn(move || {
        WORKER_SLOT.set(slot);
        let mut raised: Option<bool> = None;
        loop {
            // Wait before taking a queue item: a low-commit worker must not
            // hold a pipeline that keeps the startup hold from draining.
            if let Some((index, _)) = hold_role {
                wait_for_commit(index);
            }
            let asked = Instant::now();
            let Some(pending) = next(hold_role) else {
                WORKERS.fetch_sub(1, Ordering::Relaxed);
                return;
            };
            let raise = raised_now(startup_active(), raise_in_hold());
            if raised != Some(raise) {
                raised = Some(raise);
                // SAFETY: a plain call on this worker thread.
                unsafe {
                    use windows::Win32::System::Threading::*;
                    let priority =
                        if raise { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_BELOW_NORMAL };
                    let _ = SetThreadPriority(GetCurrentThread(), priority);
                }
            }
            let began = Instant::now();
            BUSY.fetch_add(1, Ordering::Relaxed);
            {
                // A compiler crash here parks the worker; the guard watcher
                // completes its queue item and accounts for its worker slot.
                let _compile = Compile::begin(slot, &pending);
                pending.make();
            }
            BUSY.fetch_sub(1, Ordering::Relaxed);
            let ns = |duration: Duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
            WORKER_NS[0].fetch_add(ns(began - asked), Ordering::Relaxed);
            WORKER_NS[1].fetch_add(ns(began.elapsed()), Ordering::Relaxed);
            finished(&pending);
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(error = %error, "host pipeline workers: one not started");
        false
    } else {
        WORKERS.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// Whether the workers run at normal priority while the title is held at
/// its menu ([`holding_input`]), and below normal only from then on.
/// `LARP_PIPELINE_HOLD_PRIORITY=normal|below`.
fn raise_in_hold() -> bool {
    static RAISE: OnceLock<bool> = OnceLock::new();
    *RAISE.get_or_init(|| parse_raise_in_hold(std::env::var("LARP_PIPELINE_HOLD_PRIORITY").ok().as_deref()))
}

fn parse_raise_in_hold(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("normal" | "1") => true,
        Some("below" | "below_normal" | "0") => false,
        _ => RAISE_IN_HOLD_DEFAULT,
    }
}

const RAISE_IN_HOLD_DEFAULT: bool = false;

/// Whether a worker runs at normal priority for the pipeline it makes next.
fn raised_now(holding: bool, raise_in_hold: bool) -> bool {
    holding && raise_in_hold
}

/// The workers' time since the start, in ns: waiting for a pipeline to
/// make, and making them (of which the translations' and the host's are
/// `TRANSLATION_NS` and the blobs' counts). Read by [`say_drained`].
static WORKER_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: the "host pipelines: all made" line, after
/// a batch of 10 or more.
fn say_drained() {
    use super::blobs::{LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::debug!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed),
            kept_for_draws = KEPT_FOR_DRAWS.load(Ordering::Relaxed),
            kept_compute = KEPT_COMPUTE.load(Ordering::Relaxed),
            released_unasked = RELEASED.load(Ordering::Relaxed),
            not_made_blob_on_disk = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
            lasting_waits_kept = KEPT[0].load(Ordering::Relaxed),
            lasting_waits_lost = KEPT[1].load(Ordering::Relaxed),
            lasting_wait_ms = KEPT_MS.load(Ordering::Relaxed),
            skipped_compiler_crash_list = SKIPPED_BAD.load(Ordering::Relaxed),
            workers_lost_to_compiler_crashes = GUARD_CAUGHT.load(Ordering::Relaxed),
            created_graphics = CREATED[0].load(Ordering::Relaxed),
            created_compute = CREATED[1].load(Ordering::Relaxed),
            short_wait_episodes = SHORT[0].load(Ordering::Relaxed),
            short_wait_episode_ms = SHORT[1].load(Ordering::Relaxed),
            watchdog_feeds = FEEDS.load(Ordering::Relaxed),
            resident_gb = format_args!("{:.1}", crate::host::private_resident() as f64 / 1e9),
            workers_waiting_s = WORKER_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            workers_making_s = WORKER_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            translating_s = super::TRANSLATION_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            waiting_for_translations_s =
                super::TRANSLATION_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            "host pipelines: all made"
        );
    }
}

/// Breakable-glass alpha prepass pixel shader that faults in `amdxc64` on
/// RDNA 4 (RX 9000) and RDNA 2 (RX 6000). Known RDNA 3 (RX 7000) devices keep
/// the prepass; other/unknown AMD devices use the conservative skip path.
const AMD_GLASS_PREPASS: &str = "cad3ecfdcdcf2a7d";

/// RDNA 3 devices on which the breakable-glass prepass is known to work.
/// Keep the workaround off these cards to avoid losing the glass effect.
fn glass_safe_device(device: u32) -> bool {
    matches!(
        device,
        0x744C // Navi 31
        | 0x747E // Navi 32
        | 0x73F0 | 0x7480 | 0x7483 | 0x7499 | 0x749F // Navi 33
    )
}

/// Parses `LARP_LEAVE_OUT` hashes (with an optional `0x` prefix) and invalid entries.
fn parse_leave_out(value: Option<&str>) -> (Vec<String>, Vec<String>) {
    let mut hashes = Vec::new();
    let mut invalid = Vec::new();
    for raw in value.unwrap_or_default().split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let hash = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token)
            .to_ascii_lowercase();
        if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            if !hashes.contains(&hash) {
                hashes.push(hash);
            }
        } else {
            invalid.push(token.to_owned());
        }
    }
    (hashes, invalid)
}

/// Shader hashes whose pipelines are skipped via `LARP_LEAVE_OUT=<hash>[,...]`.
fn leave_out() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        let value = std::env::var("LARP_LEAVE_OUT").ok();
        let (hashes, invalid) = parse_leave_out(value.as_deref());
        if !invalid.is_empty() {
            tracing::warn!(
                invalid = ?invalid,
                valid = hashes.len(),
                "LARP_LEAVE_OUT ignored invalid shader hash entries"
            );
        }
        hashes
    })
}

/// Whether the selected AMD adapter is not in the known-safe RDNA 3 set.
/// Unknown AMD devices stay conservative; non-AMD devices are unaffected.
fn amd_glass_prepass_affected() -> bool {
    static AFFECTED: OnceLock<bool> = OnceLock::new();
    *AFFECTED.get_or_init(|| {
        crate::host::host()
            .and_then(|h| h.adapter_ids())
            .is_some_and(|(vendor, device)| vendor == 0x1002 && !glass_safe_device(device))
    })
}

fn amd_glass_left_out(shaders: &[Arc<Shader>]) -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    if *KEEP.get_or_init(|| std::env::var_os("LARP_AMD_GLASS_PREPASS").is_some_and(|v| v == "1")) {
        return false;
    }
    amd_glass_prepass_affected()
        && shaders.iter().any(|s| s.hash.eq_ignore_ascii_case(AMD_GLASS_PREPASS))
}

/// Mesh program at whose DispatchMesh AMD's RX 9000 driver can lose the
/// device (DXGI_ERROR_DEVICE_HUNG). Identified from GPU crash breadcrumbs
/// on RX 9060 XT / RX 9070 XT; left out by default on PCI device IDs 0x75xx.
const AMD_MESH_RX9000: &str = "06a8af4c912176a2";

/// A second reported RDNA4 mesh program; only left out when explicitly named.
const AMD_MESH_ASKED: &str = "4cc64e0e379e2541";

/// RDNA4/Navi 48/Navi 44 PCI device IDs, independent of driver version.
fn amd_rx9000(device_id: u32) -> bool {
    device_id & 0xff00 == 0x7500
}

/// Parses LARP_AMD_LEAVE_OUT. Unset/default leaves out the known RX9000
/// mesh shader only on RX9000; off/0/none disables it; a comma-separated
/// list can combine default, on, and explicit 16-digit shader hashes.
fn amd_leave_out_list(value: Option<&str>, rx9000: bool) -> Vec<String> {
    let value = value.map(str::trim).filter(|v| !v.is_empty()).unwrap_or("default");
    if matches!(value.to_ascii_lowercase().as_str(), "off" | "0" | "none") {
        return Vec::new();
    }
    let mut list = Vec::new();
    for token in value.split(',').map(|t| t.trim().to_ascii_lowercase()) {
        let add = match token.as_str() {
            "default" if rx9000 => AMD_MESH_RX9000.to_owned(),
            "default" => continue,
            "on" | "1" => AMD_MESH_RX9000.to_owned(),
            h if h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()) => token,
            _ => continue,
        };
        if !list.contains(&add) {
            list.push(add);
        }
    }
    list
}

/// The AMD hashes to omit for this adapter; other vendors always get none.
fn amd_leave_out() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        let ids = crate::host::host().and_then(|h| h.adapter_ids());
        match ids {
            Some((0x1002, device)) => amd_leave_out_list(
                std::env::var("LARP_AMD_LEAVE_OUT").ok().as_deref(),
                amd_rx9000(device),
            ),
            _ => Vec::new(),
        }
    })
}

fn amd_leave_out_why(hash: &str) -> &'static str {
    match hash {
        AMD_MESH_RX9000 => "AMD RX 9000: known mesh dispatch can lose the device (LARP_AMD_LEAVE_OUT=off draws it)",
        AMD_MESH_ASKED => "AMD: explicitly named second mesh shader in LARP_AMD_LEAVE_OUT",
        _ => "AMD: explicitly named shader in LARP_AMD_LEAVE_OUT",
    }
}

/// Log the exact shader omissions once, so the workaround is visible.
fn say_left_out() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        let mut out: Vec<String> = Vec::new();
        for h in leave_out() {
            out.push(format!("{h} (named in LARP_LEAVE_OUT)"));
        }
        for h in amd_leave_out() {
            if !leave_out().contains(h) {
                out.push(format!("{h} ({})", amd_leave_out_why(h)));
            }
        }
        let glass_kept = std::env::var_os("LARP_AMD_GLASS_PREPASS").is_some_and(|v| v == "1");
        if amd_glass_prepass_affected() && !glass_kept {
            out.push(format!(
                "{AMD_GLASS_PREPASS} (AMD RDNA 2/4 or unknown-device amdxc64 breakable-glass workaround; LARP_AMD_GLASS_PREPASS=1 keeps it)"
            ));
        }
        if out.is_empty() {
            tracing::info!("pipelines left out: none");
        } else {
            tracing::info!(
                count = out.len(),
                "pipelines left out (their draws and dispatches are skipped): {}",
                out.join("; ")
            );
        }
    });
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    say_left_out();
    if !shaders.iter().any(|s| s.cull) && !leave_out().is_empty() && shaders.iter().any(|s| leave_out().contains(&s.hash)) {
        return Some("named in LARP_LEAVE_OUT");
    }
    if let Some(shader) = shaders.iter().find(|s| amd_leave_out().iter().any(|h| s.hash.eq_ignore_ascii_case(h))) {
        return Some(amd_leave_out_why(&shader.hash));
    }
    if amd_glass_left_out(shaders) {
        return Some("AMD amdxc64 breakable-glass prepass crash workaround (LARP_AMD_GLASS_PREPASS=1 keeps it)");
    }
    None
}

/// Compiler crashes and hangs recorded by the runtime guard, one per line
/// (`warm-bad.txt` beside the pipeline blobs). Ported from RedHex's
/// `pipeline/known.rs`, from eikkapine/jaxe amd 09023980: recorded entries
/// use `<key> fp=<fingerprint> ...` so older binaries still see the key in
/// column one while translator updates retry them automatically; bare
/// `<key> ...` lines remain compatible and `#` begins a comment.
pub(crate) const WARM_BAD_FILE: &str = "warm-bad.txt";

/// Pipelines not made for being on the warm-bad list: the driver's compiler
/// crashed on them before.
static SKIPPED_BAD: AtomicU64 = AtomicU64::new(0);
/// Workers the driver's compiler crashed under and `lost` replaced.
static GUARD_CAUGHT: AtomicU64 = AtomicU64::new(0);

/// The keys of the pipelines the driver's compiler crashed or hung on.
/// Loaded on first use; `LARP_WARM_BAD=0` leaves the file unread.
static BAD_KEYS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Whether `warm-bad.txt` is ignored (`LARP_WARM_BAD=0`).
fn warm_bad_disabled() -> bool {
    std::env::var("LARP_WARM_BAD").is_ok_and(|v| v.trim() == "0")
}

/// Whether the host GPU is an AMD card (read-only use of the existing host
/// detector; `host.rs` is untouched by this lane).
fn amd_host() -> bool {
    static AMD: OnceLock<bool> = OnceLock::new();
    *AMD.get_or_init(|| crate::host::host().is_some_and(|h| h.is_amd()))
}

/// What a warm-bad entry depends on besides the title: the translator with
/// its settings, the crate build, the host vendor and its driver's version.
/// A translator or driver update retries guarded pipelines automatically;
/// bare-key lines apply regardless.
fn warm_fingerprint() -> String {
    let mut h = blake3::Hasher::new();
    for source in larp_shader::sources() {
        h.update(&(source.len() as u64).to_le_bytes());
        h.update(source.as_bytes());
    }
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    h.update(&[u8::from(amd_host())]);
    h.update(&driver_version().to_le_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// The host adapter's user-mode driver version (DXGI's
/// `CheckInterfaceSupport`), 0 when it is not told.
fn driver_version() -> i64 {
    static VERSION: OnceLock<i64> = OnceLock::new();
    *VERSION.get_or_init(|| {
        use windows::Win32::Graphics::Dxgi::*;
        use windows::core::Interface;
        let Some(host) = crate::host::host() else {
            return 0;
        };
        // SAFETY: plain factory and adapter queries for a live device.
        unsafe {
            CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter1>(host.device.GetAdapterLuid()))
                .and_then(|adapter| adapter.CheckInterfaceSupport(&IDXGIDevice::IID))
                .unwrap_or(0)
        }
    })
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Formats a `warm-bad.txt` entry with the pipeline key in column one (so
/// older binaries still quarantine the key) and a tagged fingerprint so
/// translator updates retry it automatically.
fn format_bad_entry(key: &str, fingerprint: &str, reason: &str) -> String {
    if reason.is_empty() {
        format!("{key} fp={fingerprint}")
    } else {
        format!("{key} fp={fingerprint} {reason}")
    }
}

/// Pipeline keys from `warm-bad.txt` that apply to `fingerprint`.
///
/// Blank lines and `#` comments are ignored. Entries tagged with a
/// fingerprint (`<key> fp=<16-hex-fingerprint> ...`, or
/// `<16-hex-fingerprint> <32-hex-key> ...`) apply only when their
/// fingerprint matches `fingerprint`, so a translator update
/// automatically retries them. Legacy or manually added bare-key lines
/// (`<key> ...`) continue to apply regardless of fingerprint.
fn parse_bad_keys(text: &str, fingerprint: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if let Some(second) = parts.next() {
            if let Some(fp) = second.strip_prefix("fp=")
                && is_hex(fp, 16)
            {
                if fp == fingerprint {
                    keys.insert(first.to_owned());
                }
                continue;
            }
            if is_hex(first, 16) && is_hex(second, 32) {
                if first == fingerprint {
                    keys.insert(second.to_owned());
                }
                continue;
            }
        }
        keys.insert(first.to_owned());
    }
    keys
}

/// A first crash of `key`'s pipeline under `fingerprint`: a comment line, so
/// it leaves nothing out by itself ([`parse_bad_keys`] and older builds skip
/// `#` lines).
fn strike_line(key: &str, fingerprint: &str, shaders: &str) -> String {
    format!("# strike {key} fp={fingerprint} ended the compiler once: {shaders}")
}

/// Whether `listed` holds a strike for `key` under `fingerprint`.
fn has_strike(listed: &str, key: &str, fingerprint: &str) -> bool {
    let tag = format!("fp={fingerprint}");
    listed.lines().any(|line| {
        let mut parts = line.trim_start().strip_prefix("# strike ").into_iter().flat_map(str::split_whitespace);
        parts.next() == Some(key) && parts.next() == Some(tag.as_str())
    })
}

fn bad_keys<R>(f: impl FnOnce(&mut HashSet<String>) -> R) -> R {
    let mut keys = BAD_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    let keys = keys.get_or_insert_with(|| {
        if warm_bad_disabled() {
            return Default::default();
        }
        let listed = super::blobs::dir()
            .and_then(|d| std::fs::read_to_string(d.join(WARM_BAD_FILE)).ok())
            .unwrap_or_default();
        if listed.is_empty() {
            return Default::default();
        }
        parse_bad_keys(&listed, &warm_fingerprint())
    });
    f(keys)
}

fn is_bad_key(key: &str) -> bool {
    bad_keys(|keys| keys.contains(key))
}

/// Whether the driver's compiler crashes are caught
/// (default: AMD host only; `LARP_COMPILER_GUARD=0`: not, `=1`: force on).
fn guard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_COMPILER_GUARD")
            .map_or_else(|_| amd_host(), |value| value.trim() != "0")
    })
}

/// Worker threads that can be told apart by the guard, over the run.
const MAX_SLOTS: usize = 128;
/// Per worker slot: its compile crashed (set in the handler), where.
static CRASHED: [AtomicBool; MAX_SLOTS] = [const { AtomicBool::new(false) }; MAX_SLOTS];
static FAULT_ADDR: [AtomicU64; MAX_SLOTS] = [const { AtomicU64::new(0) }; MAX_SLOTS];
static FAULT_RIP: [AtomicU64; MAX_SLOTS] = [const { AtomicU64::new(0) }; MAX_SLOTS];
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
/// The event the handler signals (a Win32 handle).
static CRASH_EVENT: AtomicUsize = AtomicUsize::new(0);
/// What each slot's worker is making. Never locked by the handler.
static ACTIVE_JOBS: Mutex<Vec<Option<Arc<Pending>>>> = Mutex::new(Vec::new());

thread_local! {
    /// This worker's slot (`usize::MAX`: none).
    static WORKER_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    /// Whether this thread is inside the compile of a pipeline.
    static COMPILING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A worker's compile of `p`: noted for the guard while it lasts.
struct Compile {
    slot: usize,
}

impl Compile {
    fn begin(slot: usize, p: &Arc<Pending>) -> Compile {
        if slot < MAX_SLOTS && guard_on() {
            let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
            if jobs.len() < MAX_SLOTS {
                jobs.resize(MAX_SLOTS, None);
            }
            jobs[slot] = Some(p.clone());
            COMPILING.set(true);
        }
        Compile { slot }
    }
}

impl Drop for Compile {
    fn drop(&mut self) {
        if COMPILING.replace(false) && self.slot < MAX_SLOTS {
            let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = jobs.get_mut(self.slot) {
                *job = None;
            }
        }
    }
}

/// Installs the handler for the driver's compiler crashing (AMD's does on an
/// RX 9070 XT, and not on the same pipelines in every run: an access of the
/// first pages in `amdxc64.dll`, larp #208) and the thread that deals with
/// what it left. The handler does the least there is: it notes where,
/// signals, and leaves the worker asleep for good. No allocation, no lock,
/// no file: the crash may have been under any of them. The watcher puts the
/// pipeline on the list of those left out (`warm-bad.txt`), says it is not
/// made and starts another worker.
fn guard_start() {
    use windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler;
    use windows_sys::Win32::System::Threading::CreateEventW;
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !guard_on() {
        return;
    }
    ONCE.call_once(|| {
        // Only AMD's D3D12 compiler is known to crash so (#208): with no
        // `amdxc64.dll` in the process (other vendors, Wine/vkd3d) nothing
        // is caught, and where it is loaded only faults inside it are.
        let Some((base, end)) = amdxc_range() else {
            tracing::info!("the driver's compiler guard is not installed: amdxc64.dll is not loaded (not an AMD D3D12 driver)");
            return;
        };
        AMDXC_BASE.store(base, Ordering::Relaxed);
        AMDXC_END.store(end, Ordering::Release);
        // SAFETY: an unnamed auto-reset event, no security attributes.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            tracing::warn!("no event for the driver's compiler crashes: they are not caught");
            return;
        }
        CRASH_EVENT.store(event as usize, Ordering::Release);
        let spawned = std::thread::Builder::new().name("larp-pipeline-watch".into()).spawn(watch);
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no thread for the driver's compiler crashes: they are not caught");
            return;
        }
        // SAFETY: a handler that lives as long as the process.
        unsafe {
            AddVectoredExceptionHandler(1, Some(compiler_crashed));
        }
        tracing::info!("the driver's compiler crashing on a worker is caught (LARP_COMPILER_GUARD=0: not)");
    });
}

/// Where `amdxc64.dll` is mapped, `[base, end)`: set once by [`guard_start`]
/// before the handler is added, read by the handler without a lock.
static AMDXC_BASE: AtomicU64 = AtomicU64::new(0);
static AMDXC_END: AtomicU64 = AtomicU64::new(0);

/// The range `amdxc64.dll` is mapped at, if it is loaded.
fn amdxc_range() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let name: Vec<u16> = "amdxc64.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name; the module, if found, stays loaded with
    // the device, and the query only fills `info`.
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut info: MODULEINFO = std::mem::zeroed();
        if K32GetModuleInformation(GetCurrentProcess(), module, &mut info, std::mem::size_of::<MODULEINFO>() as u32) == 0 {
            return None;
        }
        let base = info.lpBaseOfDll as u64;
        Some((base, base + u64::from(info.SizeOfImage)))
    }
}

/// The handler: a worker inside a compile read or wrote one of the first
/// pages, at an instruction of `amdxc64.dll`. See [`guard_start`].
unsafe extern "system" fn compiler_crashed(
    info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_CONTINUE_SEARCH;
    use windows_sys::Win32::System::Threading::{SetEvent, Sleep};
    // SAFETY: the system passes a live record.
    unsafe {
        let record = &*(*info).ExceptionRecord;
        if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            || record.NumberParameters < 2
            || record.ExceptionInformation[1] >= 0x10000
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if !COMPILING.try_with(|c| c.get()).unwrap_or(false) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Only a fault of AMD's compiler itself: any other code's access
        // violation is left to its own handlers (or to end the run).
        #[cfg(target_arch = "x86_64")]
        {
            let rip = (*(*info).ContextRecord).Rip;
            if rip < AMDXC_BASE.load(Ordering::Relaxed) || rip >= AMDXC_END.load(Ordering::Acquire) {
                return EXCEPTION_CONTINUE_SEARCH;
            }
        }
        let slot = WORKER_SLOT.try_with(|s| s.get()).unwrap_or(usize::MAX);
        if slot >= MAX_SLOTS {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let _ = COMPILING.try_with(|c| c.set(false));
        FAULT_ADDR[slot].store(record.ExceptionInformation[1] as u64, Ordering::Relaxed);
        #[cfg(target_arch = "x86_64")]
        // SAFETY: the system passes a live context.
        FAULT_RIP[slot].store((*(*info).ContextRecord).Rip, Ordering::Relaxed);
        CRASHED[slot].store(true, Ordering::Release);
        let event = CRASH_EVENT.load(Ordering::Acquire);
        if event != 0 {
            // SAFETY: the event lives as long as the process.
            SetEvent(event as windows_sys::Win32::Foundation::HANDLE);
        }
        loop {
            // SAFETY: a plain sleep.
            Sleep(u32::MAX - 1);
        }
    }
}

/// How long pipelines may be in the making with none created by the driver
/// since its compiler crashed before the run is ended ([`watch`]). The
/// longest compiles seen took 14 s.
const STUCK_AFTER_CRASH: Duration = Duration::from_secs(120);

/// The thread that deals with the workers the compiler crashed under.
///
/// A crashed worker sleeps inside the driver, holding whatever the driver
/// held there: if that is a lock of its own, every later creation waits on
/// it for good and the title stands frozen. So after a crash, pipelines
/// in the making with none created or loaded by the driver for
/// [`STUCK_AFTER_CRASH`] end the run as a host failure: the pipeline is on
/// `warm-bad.txt` already, and the next run passes over it.
fn watch() {
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let created = || super::blobs::MADE.load(Ordering::Relaxed) + super::blobs::LOADED.load(Ordering::Relaxed);
    // Since the last crash: when, and the driver's creations then.
    let mut since: Option<(Instant, u64)> = None;
    loop {
        let event = CRASH_EVENT.load(Ordering::Acquire);
        let wait = if since.is_some() { 5_000 } else { INFINITE };
        // SAFETY: the event lives as long as the process.
        unsafe { WaitForSingleObject(event as windows_sys::Win32::Foundation::HANDLE, wait) };
        for slot in 0..MAX_SLOTS {
            if CRASHED[slot].swap(false, Ordering::AcqRel) {
                lost(slot);
                since = Some((Instant::now(), created()));
            }
        }
        if let Some((at, then)) = since {
            // Disarmed only by the driver creating or loading a pipeline
            // again: `lost` already took the crashed worker out of the busy
            // count, so nothing in the making right after a crash says
            // nothing about the driver's state. While nothing is in the
            // making the clock restarts, so a later compile that never
            // returns (the crash left a driver lock held) still ends the run.
            if created() != then {
                since = None;
            } else if making_now() == 0 {
                since = Some((Instant::now(), then));
            } else if at.elapsed() >= STUCK_AFTER_CRASH {
                crate::host::fail(format_args!(
                    "pipelines: none created in {} s since the driver's compiler crashed, with {} in the making: \
                     the driver is stuck where the crash left it. The pipeline it crashed on is in warm-bad.txt, \
                     and the next run passes over it (larp #208; LARP_COMPILER_GUARD=0: not caught)",
                    STUCK_AFTER_CRASH.as_secs(),
                    making_now()
                ));
            }
        }
    }
}

/// The worker at `slot` is gone with the pipeline it was making.
fn lost(slot: usize) {
    let job = {
        let mut jobs = ACTIVE_JOBS.lock().unwrap_or_else(|e| e.into_inner());
        jobs.get_mut(slot).and_then(Option::take)
    };
    let Some(p) = job else {
        return;
    };
    GUARD_CAUGHT.fetch_add(1, Ordering::Relaxed);
    tracing::error!(
        key = p.key,
        shaders = ?p.shaders,
        rip = format_args!("{:#x}", FAULT_RIP[slot].load(Ordering::Relaxed)),
        address = format_args!("{:#x}", FAULT_ADDR[slot].load(Ordering::Relaxed)),
        "the driver's compiler crashed making a pipeline: it is left out, the worker is replaced (larp #208; LARP_COMPILER_GUARD=0: not caught)"
    );
    // Left out for the rest of this run either way.
    let known = bad_keys(|keys| !keys.insert(p.key.clone()));
    if !known
        && let Some(dir) = super::blobs::dir()
    {
        use std::io::Write;
        let path = dir.join(WARM_BAD_FILE);
        let fingerprint = warm_fingerprint();
        // These crashes depend on load and do not hit the same pipelines
        // every run, and a lasting pipeline left out stays broken in every
        // later run: the first crash is only a strike (a comment, which no
        // reader of the file takes as an entry); a second crash of the same
        // pipeline under the same fingerprint, in a later run, lists it.
        let listed = std::fs::read_to_string(&path).unwrap_or_default();
        let line = if has_strike(&listed, &p.key, &fingerprint) {
            format_bad_entry(&p.key, &fingerprint, &format!("ended the compiler in two runs: {:?}", p.shaders))
        } else {
            strike_line(&p.key, &fingerprint, &format!("{:?}", p.shaders))
        };
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{line}");
        }
    }
    let _ = p.made.set(None);
    std::sync::atomic::fence(Ordering::SeqCst);
    {
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
    // The crashed worker never comes back from its compile: drop its busy
    // and worker counts before replacing it, and count its queue slot done.
    BUSY.fetch_sub(1, Ordering::Relaxed);
    WORKERS.fetch_sub(1, Ordering::Relaxed);
    finished(&p);
    // Each crashed worker stays parked with what the driver allocated for
    // its compile (hundreds of MB), so replacements are bounded: past that
    // the run ends, saying so, rather than growing past the worker cap.
    let caught = GUARD_CAUGHT.load(Ordering::Relaxed);
    if caught > MAX_GUARD_REPLACEMENTS {
        crate::host::fail(format_args!(
            "pipelines: the driver's compiler crashed {caught} times in this run; each crash is noted in warm-bad.txt \
             and a pipeline that crashes it in two runs is left out from then on (larp #208; LARP_COMPILER_GUARD=0: \
             not caught)"
        ));
    } else if !spawn_worker() {
        tracing::warn!("no worker to take the place of the one the compiler crashed under");
    }
}

/// Workers [`lost`] replaces in one run before the run is ended.
const MAX_GUARD_REPLACEMENTS: u64 = 4;


/// `LARP_PRELOAD=1` (off unless set): the run only makes the pipelines the
/// list of earlier runs names, then leaves before any input, once the
/// list and the blobs are on disk; the next start finds them all and its
/// hold at the menu is short. `LARP_PRELOAD_FLUSH_S` (default 120): how long
/// it waits at most for the blob writer before leaving.
fn preload_done(made: u64) {
    super::blobs::save_created();
    // The blobs are written by their own thread: until it has none left.
    let limit = Duration::from_secs(
        std::env::var("LARP_PRELOAD_FLUSH_S").ok().and_then(|s| s.parse().ok()).unwrap_or(PRELOAD_FLUSH_S),
    );
    let began = Instant::now();
    while !flushed(super::blobs::queued_writes(), began.elapsed(), limit) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let not_written = super::blobs::queued_writes();
    tracing::info!(made, blobs_not_written = not_written, "pipelines: preload done, leaving");
    std::process::exit(0);
}

const PRELOAD_FLUSH_S: u64 = 120;

/// Whether a preload run leaves: the blob writer has none queued (and had
/// a moment to be handed the last), or `limit` has passed. With a fixed
/// wait of 10 s a run of 12 workers left 5,722 of 74,632 blobs unwritten.
fn flushed(queued: u64, waited: Duration, limit: Duration) -> bool {
    waited >= limit || (queued == 0 && waited >= Duration::from_secs(1).min(limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_glass_prepass_defaults_to_known_rdna3_devices_only() {
        for id in [0x73F0, 0x744C, 0x747E, 0x7480, 0x7483, 0x7499, 0x749F] {
            assert!(glass_safe_device(id), "{id:#06x}");
        }
        // Unknown/other AMD devices, RDNA 2 and RDNA 4 stay on the safe skip path.
        for id in [
            0, 0x164E, 0x731F, 0x73A4, 0x73A5, 0x73AF, 0x73BF, 0x73DF, 0x73EF, 0x73FF,
            0x7408, 0x7424, 0x743F, 0x74A1, 0x74FF, 0x7550, 0x7590,
        ] {
            assert!(!glass_safe_device(id), "{id:#06x}");
        }
    }

    #[test]
    fn amd_rx9000_mesh_workaround_is_scoped_by_pci_id_and_overridable() {
        let rx9000 = |value| amd_leave_out_list(value, true);
        let other = |value| amd_leave_out_list(value, false);
        assert!(amd_rx9000(0x7550)); // Navi 48
        assert!(amd_rx9000(0x7590)); // Navi 44
        assert!(!amd_rx9000(0x744c)); // RDNA 3
        assert_eq!(rx9000(None), vec![AMD_MESH_RX9000]);
        assert_eq!(other(None), Vec::<String>::new());
        assert!(rx9000(Some("off")).is_empty());
        assert!(rx9000(Some("0")).is_empty());
        assert_eq!(other(Some("on")), vec![AMD_MESH_RX9000]);
        assert_eq!(rx9000(Some("default,4cc64e0e379e2541")), vec![AMD_MESH_RX9000, AMD_MESH_ASKED]);
        assert_eq!(other(Some("4CC64E0E379E2541")), vec![AMD_MESH_ASKED]);
        assert_eq!(rx9000(Some("default,on,06a8af4c912176a2,xyz")), vec![AMD_MESH_RX9000]);
    }

    #[test]
    fn a_first_compiler_crash_is_a_strike_that_leaves_nothing_out() {
        let key = "0123456789abcdef0123456789abcdef";
        let fingerprint = "8899aabbccddeeff";
        let strike = strike_line(key, fingerprint, "[\"aa\", \"bb\"]");
        // A strike alone quarantines nothing, for this reader and older ones.
        assert!(parse_bad_keys(&strike, fingerprint).is_empty());
        assert!(has_strike(&strike, key, fingerprint));
        // Another fingerprint or key: not the same strike.
        assert!(!has_strike(&strike, key, "0011223344556677"));
        assert!(!has_strike(&strike, "ffffffffffffffffffffffffffffffff", fingerprint));
        // The second crash's entry, with the strike before it, lists the key.
        let both = format!(
            "{strike}\n{}\n",
            format_bad_entry(key, fingerprint, "ended the compiler in two runs")
        );
        assert_eq!(parse_bad_keys(&both, fingerprint), HashSet::from([key.to_owned()]));
    }

    #[test]
    fn parse_wait_budget_handles_opt_in_values() {
        assert_eq!(parse_wait_budget(None), None);
        assert_eq!(parse_wait_budget(Some("")), None);
        assert_eq!(parse_wait_budget(Some("0")), None);
        assert_eq!(parse_wait_budget(Some(" 0 ")), None);
        assert_eq!(parse_wait_budget(Some("-5")), None);
        assert_eq!(parse_wait_budget(Some("invalid")), None);
        assert_eq!(parse_wait_budget(Some("8")), Some(Duration::from_millis(8)));
        assert_eq!(parse_wait_budget(Some(" 12 ")), Some(Duration::from_millis(12)));
    }

    #[test]
    fn amd_graphics_pipeline_wait_defaults_to_eight_ms_and_is_overridable() {
        assert_eq!(
            pipeline_wait_budget_for(None, true),
            Some(Duration::from_millis(8))
        );
        assert_eq!(pipeline_wait_budget_for(None, false), None);
        assert_eq!(pipeline_wait_budget_for(Some("0"), true), None);
        assert_eq!(
            pipeline_wait_budget_for(Some("12"), true),
            Some(Duration::from_millis(12))
        );
    }

    #[test]
    fn drawn_hold_switch_parses_only_the_drawn_mode() {
        assert!(!parse_hold_drawn(None));
        assert!(!parse_hold_drawn(Some("")));
        assert!(!parse_hold_drawn(Some("all")));
        assert!(parse_hold_drawn(Some("DRAWN ")));
        assert!(parse_hold_drawn(Some("drawn")));
        assert!(parse_hold_drawn(Some(" Drawn ")));
    }

    #[test]
    fn cpu_profile_worker_counts_are_capped_by_memory() {
        let generic = larp_core::cpu::Tuning::generic;
        assert_eq!(default_workers_for(&generic(12), Some(31)), 9);
        assert_eq!(default_workers_for(&generic(12), Some(32)), 9);
        assert_eq!(default_workers_for(&generic(24), Some(31)), 12);
        assert_eq!(default_workers_for(&generic(12), Some(15)), 5);
        assert_eq!(default_workers_for(&generic(12), Some(23)), 6);
        assert_eq!(default_workers_for(&generic(12), Some(63)), 9);
        assert_eq!(default_workers_for(&generic(12), None), 8);
        assert_eq!(default_workers_for(&generic(32), Some(63)), 16);
        assert_eq!(default_workers_for(&generic(32), Some(127)), 24);
        assert_eq!(default_workers_for(&generic(64), Some(255)), 24);
        assert_eq!(default_workers_for(&generic(1), Some(7)), 2);
        assert_eq!(default_workers_for(&generic(4), Some(127)), 3);

        // A Zen 5 6C/12T profile requests 9 compile workers. A 16 GiB
        // machine may use five when the 2 GiB reserve and per-worker budget fit.
        let zen5 = larp_core::cpu::Tuning {
            compile_steady: 9,
            compile_burst: 12,
            in_world: 2,
            in_world_requested: 3,
            offline: 12,
        };
        assert_eq!(default_workers_for(&zen5, Some(15)), 5);
        assert_eq!(hold_workers_for(&zen5, Some(15)), 5);
    }

    fn pending(stage: &'static str, name: &str) -> Arc<Pending> {
        let shader = Arc::new(Shader {
            stage,
            hash: name.to_owned(),
            cull: false,
            container: Default::default(),
            container_len: 0,
            catalogued: std::sync::atomic::AtomicBool::new(true),
            builder: OnceLock::new(),
            translated: OnceLock::new(),
            quad: OnceLock::new(),
        });
        Arc::new(Pending::new(vec![shader], None))
    }

    fn drained(queue: &mut Queue) -> Vec<String> {
        std::iter::from_fn(|| queue.pop()).map(|p| p.shaders[0].hash.clone()).collect()
    }

    #[test]
    fn queue_makes_asked_first_then_first_lane_then_compute_then_graphics() {
        let mut queue = Queue::new();
        let [v1, c1, v2, c2, v3] = [
            pending("vertex", "v1"),
            pending("compute", "c1"),
            pending("vertex", "v2"),
            pending("compute", "c2"),
            pending("vertex", "v3"),
        ];
        for p in [&v1, &c1, &v2, &c2] {
            assert_eq!(queue.push(p, QUEUED, false), Some((true, false)));
        }
        assert_eq!(queue.push(&v3, QUEUED, true), Some((true, true)));
        assert_eq!(queue.push(&v1, QUEUED, false), None);
        assert_eq!(queue.push(&v2, REQUESTED, false), Some((false, false)));
        assert_eq!(drained(&mut queue), ["v2", "v3", "c1", "c2", "v1"]);
        assert_eq!(v1.queue_state.load(Ordering::Relaxed), MAKING);
    }

    #[test]
    fn queue_passes_over_one_a_title_thread_claimed() {
        let mut queue = Queue::new();
        let [a, b] = [pending("compute", "a"), pending("compute", "b")];
        queue.push(&a, QUEUED, true);
        queue.push(&b, QUEUED, false);
        a.queue_state.store(MAKING, Ordering::Relaxed);
        assert_eq!(drained(&mut queue), ["b"]);
    }

    #[test]
    fn released_pipeline_skips_late_warmup_but_accepts_a_draw_request() {
        let mut queue = Queue::new();
        let p = pending("vertex", "already-warmed");

        // A producer passed start()'s fast check before the pipeline was
        // warmed. Queue::push rechecks while holding the queue lock.
        p.warmed.store(true, Ordering::Relaxed);
        assert_eq!(queue.push(&p, QUEUED, false), None);
        assert!(queue.pop().is_none());
        assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);

        // A real first-draw request remains admissible even for a warmed PSO.
        assert_eq!(queue.push(&p, REQUESTED, false), Some((true, false)));
        assert!(Arc::ptr_eq(&queue.pop().unwrap(), &p));
        assert_eq!(p.queue_state.load(Ordering::Relaxed), MAKING);
    }


    #[test]
    fn hold_priority_switch_parses() {
        assert!(parse_raise_in_hold(Some("normal")));
        assert!(parse_raise_in_hold(Some(" 1 ")));
        assert_eq!(parse_raise_in_hold(Some("other")), RAISE_IN_HOLD_DEFAULT);
        assert!(!parse_raise_in_hold(Some("Below")));
        assert_eq!(parse_raise_in_hold(None), RAISE_IN_HOLD_DEFAULT);
    }

    #[test]
    fn the_hold_uses_cpu_burst_tuning_within_the_memory_cap() {
        let generic = larp_core::cpu::Tuning::generic;
        assert_eq!(hold_workers_for(&generic(12), Some(31)), 12);
        assert_eq!(hold_workers_for(&generic(12), Some(15)), 5);
        assert_eq!(hold_workers_for(&generic(12), Some(23)), 6);
        assert_eq!(hold_workers_for(&generic(16), Some(31)), 12);
        assert_eq!(hold_workers_for(&generic(32), Some(63)), 16);
        assert_eq!(hold_workers_for(&generic(64), Some(255)), 24);
        assert_eq!(hold_workers_for(&generic(1), None), 2);
        for (logical, ram) in [(1, None), (4, Some(7)), (12, Some(31)), (32, Some(127)), (128, Some(15))] {
            let cpu = generic(logical);
            assert!(hold_workers_for(&cpu, ram) >= default_workers_for(&cpu, ram), "{logical} {ram:?}");
        }
        assert!(!leaves(8, 9, false));
        assert!(!leaves(9, 9, true));
        assert!(leaves(9, 9, false));
        assert!(leaves(11, 9, false));
    }

    #[test]
    fn in_world_worker_lanes_keep_background_work_bounded_and_draws_responsive() {
        use WorkerLane::{All, RequestedOnly, Wait};
        assert_eq!(worker_lane(0, 2, 3, false), All);
        assert_eq!(worker_lane(1, 2, 3, false), All);
        assert_eq!(worker_lane(2, 2, 3, false), RequestedOnly);
        assert_eq!(worker_lane(3, 2, 3, false), Wait);
        assert_eq!(worker_lane(3, 2, 3, true), All);
        assert_eq!(worker_lane(3, 2, 4, false), RequestedOnly);
    }

    #[test]
    fn requested_only_workers_do_not_drain_background_preloads() {
        let mut queue = Queue::new();
        let [background, requested] = [
            pending("vertex", "background"),
            pending("vertex", "requested"),
        ];
        queue.push(&background, QUEUED, false);
        queue.push(&requested, REQUESTED, false);
        assert!(Arc::ptr_eq(&queue.pop_requested().unwrap(), &requested));
        assert_eq!(requested.queue_state.load(Ordering::Relaxed), MAKING);
        assert_eq!(queue.pop_requested().is_none(), true);
        assert_eq!(queue.pop().unwrap().shaders[0].hash, "background");
    }

    #[test]
    fn a_preload_run_leaves_when_the_writer_has_none_queued_or_at_its_limit() {
        let s = Duration::from_secs;
        assert!(!flushed(5, s(0), s(120)));
        assert!(!flushed(5, s(119), s(120)));
        assert!(flushed(5, s(120), s(120)));
        // Not in its first second: the last blobs may not be queued yet.
        assert!(!flushed(0, Duration::from_millis(500), s(120)));
        assert!(flushed(0, s(1), s(120)));
        assert!(flushed(0, s(0), s(0)));
    }

    #[test]
    fn workers_are_raised_only_while_the_title_is_held_and_only_if_asked() {
        assert!(raised_now(true, true));
        assert!(!raised_now(false, true));
        assert!(!raised_now(true, false));
        assert!(!raised_now(false, false));
    }

    #[test]
    fn preload_ram_floors_stop_drawn_and_unseen_groups_independently() {
        let checks = PreloadChecks::new();
        assert!(checks.allows(true, PRELOAD_DRAWN_FLOOR, || Some((1 << 30, 8 << 30)), || None).is_err());
        assert!(checks.allows(false, PRELOAD_UNSEEN_FLOOR, || Some((8 << 30, 8 << 30)), || None).is_ok());
        assert!(checks.allows(true, PRELOAD_DRAWN_FLOOR, || Some((8 << 30, 8 << 30)), || None).is_err());
    }

    #[test]
    fn preload_card_ceiling_stops_both_groups() {
        let checks = PreloadChecks::new();
        assert_eq!(
            checks.allows(true, PRELOAD_DRAWN_FLOOR, || None, || Some((100, 61))),
            Err(PreloadStop::CardMemory)
        );
        assert_eq!(
            checks.allows(false, PRELOAD_UNSEEN_FLOOR, || None, || None),
            Err(PreloadStop::CardMemory)
        );
        assert!(preload_card_allows(None));
        assert!(preload_card_allows(Some((100, 60))));
        assert!(!preload_card_allows(Some((100, 61))));
    }

    #[test]
    fn preload_failure_count_excludes_expected_memory_deferrals_and_policy_skips() {
        assert_eq!(preload_failed_count(60_619, 2_464, 2_686, 0, 2_208, 53_259, 0, 0, 2, 0), 0);
        assert_eq!(preload_failed_count(100, 20, 10, 0, 5, 50, 5, 0, 5, 0), 5);
        assert_eq!(preload_failed_count(100, 20, 10, 0, 5, 50, 5, 0, 5, 2), 7);
        // Verified manifest and native compute-library hits are both completed work.
        assert_eq!(preload_failed_count(100, 20, 10, 0, 5, 50, 5, 5, 5, 0), 0);
        // 20 created + 10 blob-loaded + 5 library-loaded = 35 completed.
        assert_eq!(preload_failed_count(35, 20, 10, 5, 0, 0, 0, 0, 0, 0), 0);
    }

    #[test]
    fn preload_headroom_requires_both_physical_ram_and_commit() {
        assert!(preload_headroom_allows(Some((8 << 30, 8 << 30)), PRELOAD_UNSEEN_FLOOR));
        assert!(!preload_headroom_allows(Some((3 << 30, 8 << 30)), PRELOAD_UNSEEN_FLOOR));
        assert!(!preload_headroom_allows(Some((8 << 30, 3 << 30)), PRELOAD_UNSEEN_FLOOR));
        assert!(preload_headroom_allows(None, PRELOAD_UNSEEN_FLOOR));
    }
}


#[cfg(test)]
mod leave_out_tests {
    use super::parse_leave_out;

    #[test]
    fn parses_prefixed_and_unprefixed_hashes_case_insensitively() {
        let (hashes, invalid) = parse_leave_out(Some(
            " 0xC10E7D95D8266D2A, 0X43FC2AF1F70920F1, c10e7d95d8266d2a, ",
        ));
        assert_eq!(hashes, [
            "c10e7d95d8266d2a",
            "43fc2af1f70920f1",
        ]);
        assert!(invalid.is_empty());
    }

    #[test]
    fn reports_non_hash_tokens_and_ignores_empty_entries() {
        let (hashes, invalid) = parse_leave_out(Some(" , all,not-a-hash,0x,1234, "));
        assert!(hashes.is_empty());
        assert_eq!(invalid, ["all", "not-a-hash", "0x", "1234"]);
        assert_eq!(parse_leave_out(None), (Vec::new(), Vec::new()));
        assert_eq!(parse_leave_out(Some(" , ")), (Vec::new(), Vec::new()));
    }
}

#[cfg(test)]
mod available_ram_worker_tests {
    use super::{fit_to_free_ram, safe_worker_counts};

    const GIB: u64 = 1 << 30;

    #[test]
    fn pipeline_workers_scale_to_free_physical_ram() {
        assert_eq!(fit_to_free_ram((8, 12), None), (8, 12));
        assert_eq!(fit_to_free_ram((8, 12), Some(24 * GIB)), (8, 12));
        // Ten GiB remain after the reserve: enough for all twelve 768 MiB workers.
        assert_eq!(fit_to_free_ram((8, 12), Some(12 * GIB)), (8, 12));
        assert_eq!(fit_to_free_ram((8, 12), Some(6 * GIB)), (5, 5));
        assert_eq!(
            safe_worker_counts((12, 12), 12, Some(15), Some(6_158 << 20), true),
            (5, 5),
            "the uploaded RX 9060 XT preload log had 6,158 MiB available at worker startup"
        );
        assert_eq!(fit_to_free_ram((8, 12), Some(5 * GIB)), (4, 4));
        assert_eq!(fit_to_free_ram((8, 12), Some(3 * GIB)), (1, 1));
        assert_eq!(fit_to_free_ram((8, 12), Some(GIB)), (1, 1));
        assert_eq!(fit_to_free_ram((1, 4), Some(0)), (1, 1));
    }

    #[test]
    fn free_ram_limit_never_increases_the_requested_worker_pool() {
        for available in [0, GIB, 3 * GIB, 6 * GIB, 12 * GIB, 64 * GIB] {
            let fitted = fit_to_free_ram((4, 8), Some(available));
            assert!(fitted.0 <= 4);
            assert!(fitted.1 <= 8);
        }
    }

    #[test]
    fn explicit_worker_requests_cannot_bypass_ram_or_amd_safety_caps() {
        assert_eq!(
            safe_worker_counts((12, 12), 12, Some(15), Some(8 * GIB), true),
            (5, 5)
        );
        assert_eq!(
            safe_worker_counts((12, 12), 12, Some(15), Some(3 * GIB), true),
            (1, 1)
        );
        assert_eq!(
            safe_worker_counts((32, 32), 12, Some(15), Some(8 * GIB), false),
            (5, 5)
        );
        assert_eq!(
            safe_worker_counts((12, 12), 12, Some(31), Some(24 * GIB), true),
            (8, 8),
            "AMD compiler safety remains capped at eight; the in-world scheduler separately limits background work"
        );
        assert_eq!(
            safe_worker_counts((1, 1), 12, Some(15), Some(8 * GIB), true),
            (1, 1)
        );
    }
}


#[cfg(test)]
mod worker_hold_role_tests {
    use super::leaves;

    #[test]
    fn only_workers_past_the_steady_count_leave_after_the_hold() {
        assert!(!leaves(0, 2, false));
        assert!(!leaves(1, 2, false));
        assert!(leaves(2, 2, false));
        assert!(leaves(7, 2, false));
        assert!(!leaves(7, 2, true));
    }
}


#[cfg(test)]
mod commit_headroom_tests {
    use super::{COMMIT_ENOUGH, COMMIT_LOW, waits_for_commit};

    #[test]
    fn extra_workers_wait_below_low_commit_mark() {
        assert!(waits_for_commit(false, COMMIT_LOW - 1));
        assert!(!waits_for_commit(false, COMMIT_LOW));
        assert!(!waits_for_commit(false, COMMIT_ENOUGH));
    }

    #[test]
    fn waiting_workers_resume_only_after_hysteresis_headroom_returns() {
        assert!(waits_for_commit(true, COMMIT_LOW));
        assert!(waits_for_commit(true, COMMIT_ENOUGH - 1));
        assert!(!waits_for_commit(true, COMMIT_ENOUGH));
    }
}

#[cfg(test)]
mod world_load_tests {
    use super::{WORLD_LOAD_FLOOR, WORLD_LOAD_TIERS, under_world_load_cap,
        take_world_load_place, world_load_cap, world_load_cap_for, world_load_may_mark};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn world_load_cap_scales_with_available_commit_headroom() {
        const GIB: u64 = 1 << 30;
        assert_eq!(WORLD_LOAD_FLOOR, 256);
        assert_eq!(WORLD_LOAD_TIERS, [(16 << 30, 1024), (8 << 30, 512)]);
        assert_eq!(world_load_cap(None), 256);
        assert_eq!(world_load_cap(Some(0)), 256);
        assert_eq!(world_load_cap(Some(8 * GIB - 1)), 256);
        assert_eq!(world_load_cap(Some(8 * GIB)), 512);
        assert_eq!(world_load_cap(Some(16 * GIB - 1)), 512);
        assert_eq!(world_load_cap(Some(16 * GIB)), 1024);

        // A large pagefile does not make up for scarce physical RAM.
        assert_eq!(world_load_cap_for(Some(32 * GIB), Some(4 * GIB)), 256);
        assert_eq!(world_load_cap_for(Some(16 * GIB), Some(8 * GIB)), 512);
        assert_eq!(world_load_cap_for(Some(32 * GIB), Some(32 * GIB)), 1024);
        assert_eq!(world_load_cap_for(None, Some(32 * GIB)), 256);
        assert_eq!(world_load_cap_for(Some(32 * GIB), None), 256);
    }

    #[test]
    fn world_load_reservation_never_exceeds_cap_under_concurrency() {
        const THREADS: usize = 8;
        for cap in [1usize, 3, 7] {
            for _ in 0..50 {
                let marked = AtomicU64::new(0);
                let gate = std::sync::Barrier::new(THREADS);
                let placed: usize = std::thread::scope(|scope| {
                    let workers: Vec<_> = (0..THREADS).map(|_| scope.spawn(|| {
                        gate.wait();
                        usize::from(take_world_load_place(&marked, cap))
                    })).collect();
                    workers.into_iter().map(|worker| worker.join().unwrap()).sum()
                });
                assert_eq!(placed, cap);
                assert_eq!(marked.load(Ordering::Relaxed), cap as u64);
            }
        }
    }

    #[test]
    fn world_load_is_disabled_by_low_commit_and_stops_at_exact_cap() {
        assert!(world_load_may_mark(0, 256, false));
        assert!(world_load_may_mark(255, 256, false));
        assert!(!world_load_may_mark(256, 256, false));
        assert!(!world_load_may_mark(0, 256, true));
        assert!(under_world_load_cap(0, 256));
        assert!(!under_world_load_cap(u64::MAX, 256));
    }
}

