//! DStorage-side host memory pressure gate.
//!
//! The decoded caches are optional performance hints. On low physical RAM or
//! low system commit headroom, drop their retained bytes and stop admitting new
//! cache entries. Resume only after both resources recover, avoiding rapid toggles.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const CHECK_EVERY: u64 = 128;
const ENTER_PHYSICAL: u64 = 1 << 30;
const RESUME_PHYSICAL: u64 = 2 << 30;
const ENTER_COMMIT: u64 = 4 << 30;
const RESUME_COMMIT: u64 = 6 << 30;

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static CHECKING: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// A fast snapshot for callers that already hold a store lock. This must not
/// refresh the pressure state, because the refresh path may acquire that lock.
pub(super) fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Whether RAM/commit pressure is active. The Windows query is amortized over
/// DStorage requests; the fast path is one relaxed atomic read.
pub(super) fn active() -> bool {
    if REQUESTS.fetch_add(1, Ordering::Relaxed).is_multiple_of(CHECK_EVERY)
        && !CHECKING.swap(true, Ordering::Acquire)
    {
        refresh();
        CHECKING.store(false, Ordering::Release);
    }
    ACTIVE.load(Ordering::Acquire)
}

fn refresh() {
    let Some((physical, commit)) = available_headroom() else {
        return;
    };
    let was_active = ACTIVE.load(Ordering::Acquire);
    let is_active = pressure_state(was_active, physical, commit);
    if is_active == was_active {
        return;
    }
    ACTIVE.store(is_active, Ordering::Release);
    if is_active {
        let (inflate_entries, inflate_bytes) = super::inflate_cache::trim_cache();
        let (queued_entries, queued_bytes) = super::store::trim_pending();
        tracing::warn!(
            physical_mb = physical >> 20,
            commit_mb = commit >> 20,
            inflate_entries,
            inflate_mb = inflate_bytes >> 20,
            queued_entries,
            queued_mb = queued_bytes >> 20,
            "dstorage: low system RAM/commit headroom; decoded caches purged and new cache retention paused"
        );
    } else {
        tracing::info!(
            physical_mb = physical >> 20,
            commit_mb = commit >> 20,
            "dstorage: system RAM/commit headroom recovered; bounded decoded-cache retention resumed"
        );
    }
}

fn pressure_state(was_active: bool, physical: u64, commit: u64) -> bool {
    if was_active {
        physical < RESUME_PHYSICAL || commit < RESUME_COMMIT
    } else {
        physical < ENTER_PHYSICAL || commit < ENTER_COMMIT
    }
}

#[cfg(windows)]
fn available_headroom() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: this is a plain Win32 output structure; dwLength is set to its exact size.
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: GlobalMemoryStatusEx fills the correctly sized output structure.
    (unsafe { GlobalMemoryStatusEx(&mut memory) } != 0)
        .then_some((memory.ullAvailPhys, memory.ullAvailPageFile))
}

#[cfg(not(windows))]
fn available_headroom() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_low_physical_ram_or_commit_activates_pressure() {
        assert!(pressure_state(false, (768 << 20), 8 << 30));
        assert!(pressure_state(false, 8 << 30, 1 << 30));
        assert!(!pressure_state(false, 2 << 30, 8 << 30));
    }

    #[test]
    fn both_resources_must_recover_before_caches_resume() {
        assert!(pressure_state(true, 3 << 30, 5 << 30));
        assert!(pressure_state(true, 1 << 30, 8 << 30));
        assert!(!pressure_state(true, 3 << 30, 7 << 30));
    }
}
