//! Build- and adapter-scoped warm manifest for recorded title pipelines.
//!
//! Maps the title's stable pipeline key to the driver's blob name. On a
//! matching build, an existing blob lets the warm-up worker release the
//! unasked graphics pipeline without reconstructing its host description.
//! A mismatch, missing blob or changed shader/replacement identity falls back
//! to the normal path. The file is atomically replaced and torn records are
//! ignored.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const FILE: &str = "warm-manifest-v1.bin";
const REBUILD_FILE: &str = "warm-manifest-v1.rebuild";
const MAGIC: &[u8; 8] = b"LARPWARM";
const IDENTITY: usize = 32;
const HEADER: usize = MAGIC.len() + IDENTITY;
const RECORD: usize = 32;

const RUNTIME_ONLY: [&str; 70] = [
    "LARP_PRELOAD",
    "LARP_COPY_SLAB",
    "LARP_TEXEVENT_THREADS",
    "LARP_DSTORAGE_STAGING_MB",
    "LARP_KEEP_GRAPHICS_PIPELINES",
    "LARP_KEEP_DRAWN_PIPELINES",
    "LARP_KEEP_WORLD_LOAD",
    "LARP_KEPT_MIPS_MB",
    "LARP_QUAD_PREWARM",
    "LARP_QUAD_VARIANT_WAIT",
    "LARP_PIPELINE_WAIT_MS",
    "LARP_PIPELINE_HOLD_PRIORITY",
    "LARP_PIPELINE_BLOBS_MEMORY_MB",
    "LARP_WORKER_STACK_MB",
    "LARP_LOG",
    "LARP_CARD_TIMES",
    "LARP_TRACY_FINE",
    "LARP_TRACY_WAIT",
    "LARP_WARM_MANIFEST",
    "LARP_STALL_S",
    "LARP_STACKS",
    "LARP_STACKS_AT_KILL",
    "LARP_TITLE_WATCHDOG",
    "LARP_HIDE_PIPELINE_BANNER",
    "LARP_GAME_LANGUAGE",
    "LARP_VSYNC",
    "LARP_TEARING",
    "LARP_SUBMIT_AHEAD",
    "LARP_SEND_AS_PREPARED_PARTS",
    "LARP_SEND_AS_PREPARED_MIN_WEIGHT",
    "LARP_SEND_AS_PREPARED_MAX_INFLIGHT",
    "LARP_FRAME_BATCH_POOL",
    "LARP_DSTORAGE_ORDERING",
    "LARP_TRIM_LIST_BUFFERS",
    "LARP_GROW_COUNTS_COPIES",
    "LARP_INFLATE",
    // The launcher adds these only for gameplay. They do not change DXIL,
    // replacements, pipeline descriptions, or the driver's cached blob.
    "LARP_GAME_DIR",
    "LARP_CONTROLS",
    "LARP_PROMPTS",
    "LARP_DESCRIPTOR_STRIPES",
    "LARP_PIPELINE_HOLD",
    "LARP_D3D12_DRED",
    "LARP_SDL_PATH",
    // Worker scheduling, first-use retention and compiler-guard switches do
    // not change translated shader code or the PSO description. In particular,
    // the offline preloader and game may intentionally use different worker
    // counts; that must not invalidate their shared PSO manifest.
    "LARP_PIPELINE_WORKERS",
    "LARP_IN_WORLD_PIPELINE_WORKERS",
    "LARP_DEFER_CACHED_COMPUTE",
    "LARP_COMPILER_GUARD",
    "LARP_KEEP_DRAWN",
    "LARP_LEAVE_OUT",
    "LARP_WARM_BAD",
    "LARP_PIPELINE_LIBRARY",
    "LARP_NO_LIVE_QUADS",
    "LARP_RDNA4",
    "LARP_RDNA4_F16",
    "LARP_RDNA4_FLOAT",
    "LARP_BVH_FENCES",
    "LARP_HEAP_FIRST_LANE",
    "LARP_COHERENT_VIEWS",
    "LARP_JOIN_EDGES",
    "LARP_LOOP_EXIT",
    "LARP_LOOP_TAILS",
    "LARP_UNIFORM_FIRST_LANE",
    "LARP_ROOT_CONSTANTS_FIRST",
    "LARP_AMD_LEAVE_OUT",
    "LARP_AMD_GLASS_PREPASS",
    "LARP_AMD_FIXED_TILE_QUARANTINE",
    "LARP_FSR_FG_PROXY",
    "LARP_FSR_FG_ASYNC",
    "LARP_ANTILAG2",
    "LARP_FSR_SWAPCHAIN_VERSION",
];

fn identity_environment_variable(key: &str) -> bool {
    (key.starts_with("LARP_") || key.starts_with("VKD3D_"))
        && !RUNTIME_ONLY.contains(&key)
        && !key.starts_with("LARP_LOG_")
        && !key.starts_with("LARP_PRELOAD_")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Verify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Warm {
    Normal,
    Skip,
    Verify,
}

struct Loaded {
    mode: Mode,
    path: PathBuf,
    identity: [u8; IDENTITY],
    state: Mutex<State>,
}

struct State {
    entries: HashMap<[u8; 16], [u8; 16]>,
    dirty: bool,
}

static MANIFEST: OnceLock<Loaded> = OnceLock::new();
static FLUSHING: Mutex<()> = Mutex::new(());
static REBUILDING: AtomicBool = AtomicBool::new(false);
/// Number of newly mapped pipeline keys during a manifest rebuild.
static REBUILD_CHECKPOINTS: AtomicU64 = AtomicU64::new(0);
const REBUILD_CHECKPOINT_EVERY: u64 = 512;
pub(crate) static SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MISMATCHED: AtomicU64 = AtomicU64::new(0);

fn parse_mode(value: Option<&OsStr>) -> Mode {
    match value.and_then(OsStr::to_str).unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Mode::Off,
        "verify" => Mode::Verify,
        _ => Mode::On,
    }
}

pub(crate) fn mode() -> Mode {
    parse_mode(std::env::var_os("LARP_WARM_MANIFEST").as_deref())
}

pub(crate) fn warm_decision(mode: Mode, warming: bool, listed: bool, on_disk: bool) -> Warm {
    if !warming || !listed || !on_disk {
        return Warm::Normal;
    }
    match mode {
        Mode::Off => Warm::Normal,
        Mode::On => Warm::Skip,
        Mode::Verify => Warm::Verify,
    }
}

/// Read the manifest only after the native device identity and cache scope
/// are known. An incompatible/missing manifest is rebuilt by the offline
/// preloader from the actual driver blobs, in bounded child-process batches.
pub(crate) fn load(offline_preload: bool) -> io::Result<()> {
    let mode = mode();
    if mode == Mode::Off || MANIFEST.get().is_some() {
        return Ok(());
    }
    let Some(dir) = super::blobs::scoped_dir() else {
        tracing::info!("pipeline warm manifest: off, no persistent adapter-scoped blob cache");
        return Ok(());
    };
    let Some(identity) = identity(&dir) else {
        tracing::warn!("pipeline warm manifest: off, build identity could not be established");
        return Ok(());
    };
    let path = dir.join(FILE);
    let (bytes, existed) = match std::fs::read(&path) {
        Ok(bytes) => (bytes, true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Vec::new(), false),
        Err(error) => return Err(error),
    };
    let has_header = bytes.len() >= HEADER;
    let magic_matches = has_header && &bytes[..MAGIC.len()] == MAGIC;
    let identity_matches = magic_matches && bytes[MAGIC.len()..HEADER] == identity[..];
    let decoded = decode(&bytes, &identity);
    let marker = dir.join(REBUILD_FILE);
    let marker_exists = marker.is_file();
    let rebuilding = rebuild_needed(decoded.is_some(), marker_exists, offline_preload);
    if offline_preload && rebuilding && !marker_exists {
        let mut file = File::create(&marker)?;
        file.write_all(b"pipeline manifest rebuild pending")?;
        file.sync_data()?;
    }
    let file_state = if !existed {
        "missing"
    } else if !has_header {
        "truncated"
    } else if !magic_matches {
        "bad_magic"
    } else if !identity_matches {
        "identity_mismatch"
    } else {
        "compatible"
    };
    let previous_identity = if magic_matches {
        identity_tag(&bytes[MAGIC.len()..HEADER])
    } else {
        "none".to_owned()
    };
    let current_identity = identity_tag(&identity);
    let entries = decoded.unwrap_or_default();
    let count = entries.len();
    REBUILDING.store(rebuilding, Ordering::Release);
    let loaded = Loaded {
        mode,
        path,
        identity,
        state: Mutex::new(State { entries, dirty: false }),
    };
    if MANIFEST.set(loaded).is_ok() {
        if rebuilding {
            tracing::warn!(
                entries = count,
                file_state,
                marker_exists,
                file_bytes = bytes.len(),
                previous_identity = %previous_identity,
                current_identity = %current_identity,
                "pipeline warm manifest: rebuilding entries from cached driver blobs; checkpoints are resumable"
            );
        } else {
            tracing::info!(
                entries = count,
                file_state,
                marker_exists,
                current_identity = %current_identity,
                mode = ?mode,
                "pipeline warm manifest: loaded for this build and adapter"
            );
        }
    }
    Ok(())
}

fn identity_tag(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn rebuild_needed(compatible: bool, marker_exists: bool, offline_preload: bool) -> bool {
    marker_exists || (offline_preload && !compatible)
}

pub(crate) fn rebuilding() -> bool {
    REBUILDING.load(Ordering::Acquire)
}

/// Remove the rebuild marker only after every eligible record was processed
/// and its corresponding cache writes were flushed.
pub(crate) fn finish_rebuild() -> io::Result<()> {
    let Some(loaded) = MANIFEST.get() else { return Ok(()) };
    let marker = loaded.path.with_file_name(REBUILD_FILE);
    match std::fs::remove_file(marker) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    REBUILDING.store(false, Ordering::Release);
    Ok(())
}

/// Source identity for the code which determines a pipeline key, its
/// translated host description and the driver's cached-blob name. Hashing
/// the whole executable made unrelated launcher, logging or UI changes throw
/// away a valid manifest; these inputs are the narrower PSO compatibility
/// boundary. Shader translation and replacement sources have their own
/// identities below.
fn pipeline_schema_identity() -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    for source in [
        include_str!("make.rs"),
        include_str!("host.rs"),
        include_str!("blobs.rs"),
        include_str!("created.rs"),
        include_str!("../pipeline.rs"),
        include_str!("../resource.rs"),
        include_str!("../descriptor/host.rs"),
    ] {
        hash.update(&(source.len() as u64).to_le_bytes());
        hash.update(source.as_bytes());
    }
    *hash.finalize().as_bytes()
}

/// Include every input which can change translated shader code, replacement
/// bytecode, pipeline keys, the host PSO description or blob identity, plus
/// the adapter-scoped cache location. Other executable changes do not
/// invalidate reusable PSO blobs.
fn identity(dir: &Path) -> Option<[u8; IDENTITY]> {
    let mut hash = blake3::Hasher::new();
    let mut part = |bytes: &[u8]| {
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    part(b"larpers-warm-manifest-v1");
    part(dir.to_string_lossy().as_bytes());
    part(&pipeline_schema_identity());
    part(&crate::shader_cache::identity());
    part(&crate::shader_replace::identity());

    let mut vars: Vec<_> = std::env::vars_os()
        .filter(|(key, _)| key.to_str().is_some_and(identity_environment_variable))
        .collect();
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, value) in vars {
        part(key.as_os_str().as_encoded_bytes());
        part(value.as_os_str().as_encoded_bytes());
    }
    Some(*hash.finalize().as_bytes())
}

pub(crate) fn expected(key: &str) -> Option<String> {
    let loaded = MANIFEST.get()?;
    let key = hex16(key)?;
    let state = loaded.state.lock().unwrap_or_else(|e| e.into_inner());
    let name = *state.entries.get(&key)?;
    Some(to_hex(&name))
}

/// Record the blob name actually produced for this title pipeline.
pub(crate) fn note(key: &str, name: Option<String>) {
    let (Some(loaded), Some(key), Some(name)) = (MANIFEST.get(), hex16(key), name.and_then(|n| hex16(&n))) else {
        return;
    };
    let changed = {
        let mut state = loaded.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.entries.insert(key, name) != Some(name) {
            state.dirty = true;
            true
        } else {
            false
        }
    };
    if !changed || !REBUILDING.load(Ordering::Acquire) {
        return;
    }

    let checkpoint = REBUILD_CHECKPOINTS.fetch_add(1, Ordering::Relaxed) + 1;
    if checkpoint % REBUILD_CHECKPOINT_EVERY != 0 {
        return;
    }
    // Persist partial mappings during a long offline rebuild. The blob writer
    // may still be draining; the next process validates on_disk before it
    // skips a manifest entry, so an early checkpoint cannot bless a missing blob.
    match flush() {
        Some(Ok(entries)) => tracing::info!(
            entries,
            checkpoint,
            "pipeline warm manifest: resumable checkpoint saved"
        ),
        Some(Err(error)) => tracing::warn!(
            %error,
            checkpoint,
            "pipeline warm manifest: checkpoint failed; some completed mappings may need to be rebuilt"
        ),
        None => {}
    }
}

pub(crate) fn forget(key: &str) {
    let (Some(loaded), Some(key)) = (MANIFEST.get(), hex16(key)) else { return };
    let mut state = loaded.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.entries.remove(&key).is_some() {
        state.dirty = true;
    }
}

pub(crate) fn verified(key: &str, expected: &str, actual: Option<&str>) -> bool {
    if actual == Some(expected) {
        return true;
    }
    let n = MISMATCHED.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        tracing::warn!(
            pipeline = key,
            expected,
            actual = actual.unwrap_or("none"),
            "pipeline warm manifest: blob identity differs; entry will be refreshed"
        );
    }
    false
}

/// Flush after the blob writer has persisted the corresponding entries.
pub(crate) fn flush() -> Option<io::Result<usize>> {
    let loaded = MANIFEST.get()?;
    let _one = FLUSHING.lock().unwrap_or_else(|e| e.into_inner());
    let entries: Vec<([u8; 16], [u8; 16])> = {
        let mut state = loaded.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        state.entries.iter().map(|(key, name)| (*key, *name)).collect()
    };
    let count = entries.len();
    let bytes = encode(&loaded.identity, entries);
    match write_whole(&loaded.path, &bytes) {
        Ok(()) => {
            tracing::debug!(entries = count, skipped = SKIPPED.load(Ordering::Relaxed),
                mismatched = MISMATCHED.load(Ordering::Relaxed), "pipeline warm manifest: saved");
            Some(Ok(count))
        }
        Err(error) => {
            loaded.state.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
            Some(Err(error))
        }
    }
}

fn decode(bytes: &[u8], identity: &[u8; IDENTITY]) -> Option<HashMap<[u8; 16], [u8; 16]>> {
    if bytes.len() < HEADER || &bytes[..MAGIC.len()] != MAGIC || bytes[MAGIC.len()..HEADER] != identity[..] {
        return None;
    }
    let mut entries = HashMap::new();
    for record in bytes[HEADER..].chunks_exact(RECORD) {
        let (key, name) = record.split_at(16);
        if let (Ok(key), Ok(name)) = (key.try_into(), name.try_into()) {
            entries.insert(key, name);
        }
    }
    Some(entries)
}

fn encode(identity: &[u8; IDENTITY], mut entries: Vec<([u8; 16], [u8; 16])>) -> Vec<u8> {
    entries.sort_unstable();
    let mut bytes = Vec::with_capacity(HEADER + entries.len() * RECORD);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(identity);
    for (key, name) in entries {
        bytes.extend_from_slice(&key);
        bytes.extend_from_slice(&name);
    }
    bytes
}

fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!("warm-manifest-v1.{}.tmp", std::process::id()));
    let result = File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_data()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn hex16(text: &str) -> Option<[u8; 16]> {
    let digits = text.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

fn to_hex(bytes: &[u8; 16]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(32), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_gameplay_flags_do_not_invalidate_the_offline_manifest() {
        for key in [
            "LARP_GAME_DIR",
            "LARP_CONTROLS",
            "LARP_PROMPTS",
            "LARP_DESCRIPTOR_STRIPES",
            "LARP_PIPELINE_HOLD",
            "LARP_D3D12_DRED",
            "LARP_SDL_PATH",
            "LARP_PIPELINE_WORKERS",
            "LARP_IN_WORLD_PIPELINE_WORKERS",
            "LARP_DEFER_CACHED_COMPUTE",
            "LARP_COMPILER_GUARD",
            "LARP_KEEP_DRAWN",
            "LARP_LEAVE_OUT",
            "LARP_WARM_BAD",
            "LARP_PIPELINE_LIBRARY",
            "LARP_LOG_FILE",
            "LARP_PRELOAD_THREADS",
        ] {
            assert!(!identity_environment_variable(key), "{key} must be runtime-only");
        }
    }

    #[test]
    fn disabled_amd_switches_do_not_invalidate_the_pipeline_manifest() {
        for key in [
            "LARP_NO_LIVE_QUADS",
            "LARP_RDNA4",
            "LARP_RDNA4_F16",
            "LARP_RDNA4_FLOAT",
            "LARP_BVH_FENCES",
            "LARP_HEAP_FIRST_LANE",
            "LARP_COHERENT_VIEWS",
            "LARP_JOIN_EDGES",
            "LARP_LOOP_EXIT",
            "LARP_LOOP_TAILS",
            "LARP_UNIFORM_FIRST_LANE",
            "LARP_ROOT_CONSTANTS_FIRST",
            "LARP_AMD_LEAVE_OUT",
            "LARP_AMD_GLASS_PREPASS",
            "LARP_AMD_FIXED_TILE_QUARANTINE",
            "LARP_FSR_FG_PROXY",
            "LARP_FSR_FG_ASYNC",
            "LARP_ANTILAG2",
            "LARP_FSR_SWAPCHAIN_VERSION",
        ] {
            assert!(!identity_environment_variable(key), "{key} is disabled in this branch");
        }
        assert!(identity_environment_variable("LARP_SHADER_OPT"));
        assert!(identity_environment_variable("VKD3D_CONFIG"));
        assert!(!identity_environment_variable("PATH"));
    }

    #[test]
    fn offline_manifest_rebuild_is_resumable_but_gameplay_never_starts_one() {
        assert!(rebuild_needed(false, false, true));
        assert!(rebuild_needed(true, true, true));
        assert!(!rebuild_needed(true, false, true));
        assert!(!rebuild_needed(false, false, false));
    }

    #[test]
    fn manifest_round_trip_and_torn_tail() {
        let identity = [7u8; IDENTITY];
        let key = [1u8; 16];
        let name = [2u8; 16];
        let mut bytes = encode(&identity, vec![(key, name)]);
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let decoded = decode(&bytes, &identity).unwrap();
        assert_eq!(decoded.get(&key), Some(&name));
        assert!(decode(&bytes, &[8u8; IDENTITY]).is_none());
    }

    #[test]
    fn warm_decision_requires_matching_entry_and_blob() {
        assert_eq!(warm_decision(Mode::On, true, true, true), Warm::Skip);
        assert_eq!(warm_decision(Mode::Verify, true, true, true), Warm::Verify);
        assert_eq!(warm_decision(Mode::On, true, false, true), Warm::Normal);
        assert_eq!(warm_decision(Mode::On, true, true, false), Warm::Normal);
        assert_eq!(warm_decision(Mode::On, false, true, true), Warm::Normal);
        assert_eq!(warm_decision(Mode::Off, true, true, true), Warm::Normal);
    }
}
