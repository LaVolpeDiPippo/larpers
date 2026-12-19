//! Shorter retention for idle CPU-side graphics copies on memory-constrained PCs.
//!
//! This affects only loose shadow windows that are no longer held by a list,
//! descriptor slot, pass or in-flight submission. It does not move live
//! resources between system RAM and VRAM.

use std::sync::OnceLock;

const GIB_KIB: u64 = 1024 * 1024;
const AUTO_LIMIT_KIB: u64 = 24 * GIB_KIB;
const FOUR_GIB: u64 = 4 << 30;

fn installed_ram_kib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory;
    let mut kib = 0u64;
    // SAFETY: the Windows API writes one u64 to this local variable.
    let ok = unsafe { GetPhysicallyInstalledSystemMemory(&mut kib) };
    (ok != 0).then_some(kib)
}

fn parse_switch(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        // Missing, "auto" and unknown values all use the hardware default.
        _ => None,
    }
}

fn enabled_for(raw: Option<&str>, installed_kib: Option<u64>) -> bool {
    parse_switch(raw).unwrap_or_else(|| installed_kib.is_some_and(|kib| (1..=AUTO_LIMIT_KIB).contains(&kib)))
}

/// Whether the short retention policy is active for this process.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let requested = std::env::var("LARP_MEMORY_SAVER").ok();
        let on = enabled_for(requested.as_deref(), installed_ram_kib());
        if on {
            tracing::info!(
                auto = parse_switch(requested.as_deref()).is_none(),
                "memory saver: shorter idle host-copy retention for systems with limited RAM"
            );
        }
        on
    })
}

/// Retention timeout for loose shadow windows. Preserve the existing emergency
/// timeout (2 s below 2 GiB free RAM); otherwise use the short policy's 5/3 s.
fn effective_idle_ms(base_ms: u64, available_physical: Option<u64>, saver_on: bool) -> u64 {
    if !saver_on {
        return base_ms;
    }
    let short_ms = if available_physical.is_some_and(|bytes| bytes < FOUR_GIB) {
        3_000
    } else {
        5_000
    };
    base_ms.min(short_ms)
}

pub(crate) fn idle_ms(base_ms: u64, available_physical: Option<u64>) -> u64 {
    effective_idle_ms(base_ms, available_physical, enabled())
}

#[cfg(test)]
mod tests {
    use super::{AUTO_LIMIT_KIB, FOUR_GIB, enabled_for, idle_ms, parse_switch};

    #[test]
    fn automatic_policy_is_limited_to_24_gib_installed_ram() {
        assert!(!enabled_for(None, None));
        assert!(enabled_for(None, Some(16 * 1024 * 1024)));
        assert!(enabled_for(None, Some(AUTO_LIMIT_KIB)));
        assert!(!enabled_for(None, Some(AUTO_LIMIT_KIB + 1)));
        assert!(!enabled_for(None, Some(0)));
    }

    #[test]
    fn explicit_switch_overrides_the_installed_ram_default() {
        assert_eq!(parse_switch(Some("1")), Some(true));
        assert_eq!(parse_switch(Some(" On ")), Some(true));
        assert_eq!(parse_switch(Some("0")), Some(false));
        assert_eq!(parse_switch(Some("off")), Some(false));
        assert_eq!(parse_switch(Some("auto")), None);
        assert_eq!(parse_switch(None), None);
        assert!(enabled_for(Some("1"), Some(32 * 1024 * 1024)));
        assert!(!enabled_for(Some("0"), Some(16 * 1024 * 1024)));
    }

    #[test]
    fn short_retention_keeps_the_existing_emergency_floor() {
        use super::effective_idle_ms;
        assert_eq!(effective_idle_ms(10_000, Some(8 << 30), true), 5_000);
        assert_eq!(effective_idle_ms(10_000, Some(3 << 30), true), 3_000);
        assert_eq!(effective_idle_ms(2_000, Some(1 << 30), true), 2_000);
        assert_eq!(effective_idle_ms(10_000, None, true), 5_000);
        assert_eq!(effective_idle_ms(10_000, Some(8 << 30), false), 10_000);
    }
}
