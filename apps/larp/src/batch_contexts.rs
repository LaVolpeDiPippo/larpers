//! Small expansion of the Series X frame-job context pool.
//! The hook is restricted to the exact 1.0.2.1 image and verifies the call
//! bytes before changing the returned pool size.

use std::sync::atomic::{AtomicUsize, Ordering};

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const CALL: usize = 0x5ad_a160;
const ORIGINAL: [u8; 5] = [0xe8, 0xdb, 0x4d, 0x5f, 0xff];
const POOL_SIZE: usize = 0x50c_ef40;
static LOOKUP: AtomicUsize = AtomicUsize::new(0);

fn pool_count(count: u32, raw: Option<&str>) -> u32 {
    if let Some(size) = raw
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|n| (3..=32).contains(n))
        && count != 0
    {
        return count.max(size);
    }

    // The supported title asks for three contexts. Four times the original
    // pool provides room for overlapping frame jobs without shrinking any
    // larger lookup result. Each context occupies about 38.5 KiB.
    count.saturating_mul(4).min(4096).max(count)
}

extern "system" fn batch_count(table: usize, buckets: u32, pool: u32, default: u32) -> u32 {
    // SAFETY: install publishes the original target before redirecting the call.
    let lookup: extern "system" fn(usize, u32, u32, u32) -> u32 =
        unsafe { std::mem::transmute(LOOKUP.load(Ordering::Acquire)) };
    let original = lookup(table, buckets, pool, default);
    let raw = std::env::var("LARP_FRAME_BATCH_POOL").ok();
    if let Some(value) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && value.parse::<u32>().ok().filter(|n| (3..=32).contains(n)).is_none()
    {
        tracing::warn!(raw = value, "ignoring invalid LARP_FRAME_BATCH_POOL (expected integer 3..=32)");
    }
    let contexts = pool_count(original, raw.as_deref());
    tracing::info!(original, contexts, "frame batch pool size");
    contexts
}

/// # Safety
/// The image for this exact build must be mapped and title execution must not
/// have started. The patch also verifies the five original bytes at CALL.
pub(super) unsafe fn install(hash: &str, base: usize) {
    if hash != BUILD {
        return;
    }
    LOOKUP.store(base + POOL_SIZE, Ordering::Release);
    // SAFETY: the hash and expected bytes identify this build's lookup call.
    if let Err(error) =
        unsafe { larp_loader::call_site(base + CALL, &ORIGINAL, batch_count as *const () as usize) }
    {
        tracing::warn!(%error, "frame batch pool expansion unavailable");
    }
}

#[cfg(test)]
mod tests {
    use super::{ORIGINAL, CALL, POOL_SIZE, pool_count};

    #[test]
    fn startup_call_targets_the_pool_size_lookup() {
        assert_eq!(ORIGINAL[0], 0xe8);
        let displacement = i32::from_le_bytes(ORIGINAL[1..].try_into().unwrap());
        assert_eq!((CALL + 5).wrapping_add_signed(displacement as isize), POOL_SIZE);
    }

    #[test]
    fn expands_the_supported_three_context_pool_to_twelve() {
        assert_eq!(pool_count(3, None), 12);
    }

    #[test]
    fn override_is_bounded_and_never_shrinks_an_existing_pool() {
        for raw in [None, Some(""), Some("2"), Some("33"), Some("-1"), Some("bad")] {
            assert_eq!(pool_count(3, raw), 12);
        }
        for n in 3..=32 {
            assert_eq!(pool_count(3, Some(&format!(" {n} "))), n);
        }
        assert_eq!(pool_count(0, Some("3")), 0);
        assert_eq!(pool_count(40, Some("3")), 40);
    }

    #[test]
    fn multiplication_is_saturating_and_bounded_for_small_pool_results() {
        assert_eq!(pool_count(1, None), 4);
        assert_eq!(pool_count(1024, None), 4096);
        assert_eq!(pool_count(5000, None), 5000);
        assert_eq!(pool_count(u32::MAX, None), u32::MAX);
    }
}
