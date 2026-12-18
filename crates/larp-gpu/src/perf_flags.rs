//! Environment-variable feature flags for GPU CPU-overhead optimizations.
//! Every optimization defaults to ON; set `<FLAG>=0` or `<FLAG>=off` to
//! disable it for A/B testing without rebuilding.

use std::sync::OnceLock;

#[inline]
pub(crate) fn env_bool(cell: &OnceLock<bool>, var: &str, label: &str) -> bool {
    *cell.get_or_init(|| {
        let on = flag_on(std::env::var_os(var).as_deref());
        tracing::info!(on, "perf: {label} ({var})");
        on
    })
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. Trim values because cmd batch assignments can preserve spaces.
fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Whether an opt-in performance feature was explicitly enabled.
fn flag_explicit_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_some_and(|v| {
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

#[inline]
pub(crate) fn fast_heap_tables() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_FAST_HEAP_TABLES", "fast heap table cache")
}

#[inline]
pub(crate) fn opt_copy_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_COPY_BATCH", "copy-upload batching & coalescing")
}

#[inline]
pub(crate) fn opt_view_mirror() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_VIEW_MIRROR", "descriptor view mirror fast path")
}

#[inline]
pub(crate) fn opt_list_reuse() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_OPT_LIST_REUSE", "command-list reset/recycle fast path")
}

#[inline]
pub(crate) fn upload_arena_shared() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_UPLOAD_ARENA_SHARED", "share spare texture upload arenas")
}

#[inline]
pub(crate) fn upload_arena_ahead() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_UPLOAD_ARENA_AHEAD", "prepare texture upload arenas ahead of bursts")
}

#[inline]
pub(crate) fn heap_grow_one() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_HEAP_GROW_ONE", "serialize heap growth and prepare upload heaps ahead")
}

pub(crate) fn upload_heap_retain() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_UPLOAD_HEAP_RETAIN", "retain a bounded upload heap reserve under RAM pressure")
}

/// Release cold GPU-backed command-list scratch chunks when card memory is
/// at its working target. Defaults on; set LARP_TRIM_LIST_BUFFERS=0 to retain
/// the old always-pool behavior for A/B testing.
pub(crate) fn trim_list_buffers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_TRIM_LIST_BUFFERS", "trim idle GPU-backed list buffers under card-memory pressure")
}

/// Count copies already admitted since the last card-memory sample when
/// deciding whether streamed texture heaps may grow.
pub(crate) fn grow_counts_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_GROW_COUNTS_COPIES", "include admitted card copies in the texture-growth budget")
}

pub(crate) fn async_resident() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(&ON, "LARP_ASYNC_RESIDENT", "asynchronous residency of read-only textures")
}

/// Allow FSR interpolation to overlap the next title frame on AMD's
/// asynchronous workload path. This stays opt-in: a sibling native-Windows
/// RDNA4 VODKA build reported device removal with asynchronous compute on an
/// RX 9070 XT, so the 9060 XT should use the synchronous path until verified
/// on that exact adapter/driver. Set LARP_FSR_FG_ASYNC=1 to A/B test it.
/// Whether to install the title's native fence wait detour on supported builds.
pub fn opt_fence_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag_explicit_on(std::env::var_os("LARP_OPT_FENCE_WAIT").as_deref());
        tracing::info!(on, "perf: title fence wait (LARP_OPT_FENCE_WAIT; explicit opt-in)");
        on
    })
}

pub(crate) fn fsr_fg_async() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag_explicit_on(std::env::var_os("LARP_FSR_FG_ASYNC").as_deref());
        tracing::info!(on, "perf: FSR frame-generation async compute (LARP_FSR_FG_ASYNC; explicit opt-in)");
        on
    })
}

pub(crate) fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    env_bool(
        &ON,
        "LARP_OPT_RELEASE_HELD",
        "non-blocking release_held + bounded COM reaper",
    )
}


/// Whether the active adapter is a verified AMD RDNA4 device.
static RDNA4: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record the architecture before the first translation or GPU submission.
pub(crate) fn set_rdna4(on: bool) {
    RDNA4.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the active native adapter was positively identified as RDNA4.
pub(crate) fn is_rdna4() -> bool {
    RDNA4.load(std::sync::atomic::Ordering::Relaxed)
}

/// Whether the active adapter is the RX 9060 XT / RX 9060 family (PCI ID 0x7590).
static RX9060: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_rx9060(on: bool) {
    RX9060.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn is_rx9060() -> bool {
    RX9060.load(std::sync::atomic::Ordering::Relaxed)
}

/// Keep recently emptied 4 MiB ray-tracing heaps alive on the RX 9060 XT.
/// This avoids destroying/reusing a placed heap immediately after its last
/// sparse-tile unmap. The policy is deliberately limited to the exact RX 9060
/// PCI ID and can be disabled for A/B testing.
pub(crate) fn fixed_tile_quarantine() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_rx9060() && env_bool(
        &ON,
        "LARP_AMD_FIXED_TILE_QUARANTINE",
        "RX 9060 fixed ray-tracing tile heap quarantine",
    )
}

pub(crate) fn is_rx9060_adapter(is_amd: bool, device_id: u32) -> bool {
    is_amd && device_id == 0x7590
}

#[cfg(test)]
mod rx9060_tests {
    use super::is_rx9060_adapter;

    #[test]
    fn rx9060_optimization_gate_uses_only_the_amd_7590_device_id() {
        assert!(is_rx9060_adapter(true, 0x7590));
        assert!(!is_rx9060_adapter(false, 0x7590));
        assert!(!is_rx9060_adapter(true, 0x7550));
        assert!(!is_rx9060_adapter(true, 0x7551));
        assert!(!is_rx9060_adapter(true, 0x7591));
    }
}

/// Exact DXGI IDs confirmed for RDNA4 products. Unknown IDs deliberately stay on
/// the generic shader lowering; do not replace this whitelist with a broad range.
const RDNA4_DEVICE_IDS: [u32; 3] = [
    0x7550, // RX 9070 XT / 9070 / 9070 GRE
    0x7551, // Radeon AI PRO R9700
    0x7590, // RX 9060 XT / RX 9060
];

pub(crate) fn is_rdna4_adapter(is_amd: bool, device_id: u32) -> bool {
    is_amd && RDNA4_DEVICE_IDS.contains(&device_id)
}

#[cfg(test)]
mod rdna4_tests {
    use super::is_rdna4_adapter;
    #[test]
    fn exact_rdna4_allowlist_is_vendor_gated() {
        assert!(is_rdna4_adapter(true, 0x7590));
        assert!(!is_rdna4_adapter(false, 0x7590));
        assert!(!is_rdna4_adapter(true, 0x7591));
        assert!(!is_rdna4_adapter(true, 0x744C));
    }
}

#[cfg(test)]
mod tests {
    use super::flag_on;
    use std::ffi::OsStr;

    #[test]
    fn unset_or_other_values_leave_the_optimization_on() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new(""))));
    }

    #[test]
    fn zero_or_off_turn_it_off_even_with_spaces() {
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(!flag_on(Some(OsStr::new(v))), "{v:?} should turn the flag off");
        }
    }

    #[test]
    fn async_fsr_is_enabled_only_by_an_explicit_true_value() {
        use super::flag_explicit_on;
        assert!(!flag_explicit_on(None));
        assert!(!flag_explicit_on(Some(OsStr::new("0"))));
        assert!(!flag_explicit_on(Some(OsStr::new("off"))));
        for v in ["1", "on", "TRUE", " yes ", "\t1\r\n"] {
            assert!(flag_explicit_on(Some(OsStr::new(v))), "{v:?} should opt in");
        }
    }
}
