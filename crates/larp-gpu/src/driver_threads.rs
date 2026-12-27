//! Optional NVIDIA shader-compiler thread placement.
//!
//! `LARP_DRIVER_CORES=<n>` restricts only threads whose Windows name starts
//! with `D3D Background Thread`. During bulk pipeline compilation they are
//! returned to the full process affinity mask; during gameplay they share
//! only the selected processors. This is opt-in and does not pin game threads.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

static FRAME: AtomicU64 = AtomicU64::new(0);

/// Processors used by the title's rendering threads, when known.
pub fn set_frame_processors(mask: u64) {
    FRAME.store(mask, Relaxed);
}

fn parse(value: Option<&str>) -> Option<u32> {
    value?.trim().parse().ok().filter(|n| (1..64).contains(n))
}

fn is_driver_thread(name: &str) -> bool {
    name.starts_with("D3D Background Thread")
}

fn processors(allowed: u64, frame: u64, n: u32) -> u64 {
    let free = if frame == 0 { 0 } else { allowed & !frame };
    let mut selected = if free.count_ones() >= n { free } else { allowed };
    let limit = n.min(selected.count_ones());
    // Retain the highest-index logical processors. On hybrid Intel CPUs
    // these are commonly the E-cores, leaving the P-cores to the game.
    while selected.count_ones() > limit {
        selected &= selected - 1;
    }
    selected
}

struct Bound {
    at: Instant,
    mask: u64,
}

/// Apply the optional placement, at most once every five seconds.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn sync(bulk: bool) {
    use std::sync::Mutex;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};

    static WANTED: OnceLock<Option<u32>> = OnceLock::new();
    let Some(n) = *WANTED.get_or_init(|| parse(std::env::var("LARP_DRIVER_CORES").ok().as_deref())) else {
        return;
    };
    static LAST: Mutex<Option<Bound>> = Mutex::new(None);
    let Ok(mut last) = LAST.try_lock() else { return };

    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: the process's own pseudo-handle and two writable values.
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } == 0 || allowed == 0 {
        return;
    }
    let mask = if bulk { allowed as u64 } else {
        processors(allowed as u64, FRAME.load(Relaxed), n)
    };
    let changed = last.as_ref().is_none_or(|bound| bound.mask != mask);
    if !changed && last.as_ref().is_some_and(|bound| bound.at.elapsed() < Duration::from_secs(5)) {
        return;
    }
    let threads = bind(mask as usize);
    if changed {
        tracing::info!(
            threads,
            processors = mask.count_ones(),
            mask = format_args!("{mask:#x}"),
            bulk,
            "NVIDIA shader compiler threads: processor placement updated (LARP_DRIVER_CORES)"
        );
    }
    *last = Some(Bound { at: Instant::now(), mask });
}

#[cfg(not(all(windows, target_arch = "x86_64")))]
pub(crate) fn sync(_bulk: bool) {}

#[cfg(all(windows, target_arch = "x86_64"))]
fn bind(mask: usize) -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, THREADENTRY32, TH32CS_SNAPTHREAD,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetThreadDescription, OpenThread, SetThreadAffinityMask,
        THREAD_QUERY_INFORMATION, THREAD_SET_INFORMATION,
    };

    let mut bound = 0;
    // SAFETY: the snapshot and opened thread handles are closed here. The
    // thread-description buffer is owned by the system and freed with LocalFree.
    unsafe {
        let me = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == me {
                let thread = OpenThread(
                    THREAD_QUERY_INFORMATION | THREAD_SET_INFORMATION,
                    0,
                    entry.th32ThreadID,
                );
                if !thread.is_null() {
                    let mut description: *mut u16 = std::ptr::null_mut();
                    if GetThreadDescription(thread, &mut description) >= 0 && !description.is_null() {
                        let mut len = 0usize;
                        while *description.add(len) != 0 {
                            len += 1;
                        }
                        let name = String::from_utf16_lossy(std::slice::from_raw_parts(description, len));
                        LocalFree(description.cast());
                        if is_driver_thread(&name) && SetThreadAffinityMask(thread, mask) != 0 {
                            bound += 1;
                        }
                    }
                    CloseHandle(thread);
                }
            }
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    bound
}

#[cfg(test)]
mod tests {
    use super::{is_driver_thread, parse, processors};

    #[test]
    fn only_a_valid_processor_count_enables_the_limiter() {
        for value in [None, Some(""), Some("0"), Some("off"), Some("64"), Some("-2")] {
            assert_eq!(parse(value), None);
        }
        assert_eq!(parse(Some(" 4 ")), Some(4));
    }

    #[test]
    fn matches_only_nvidia_d3d_background_threads() {
        assert!(is_driver_thread("D3D Background Thread"));
        assert!(is_driver_thread("D3D Background Thread 0"));
        assert!(is_driver_thread("D3D Background Thread - Worker"));
        assert!(!is_driver_thread("D3D12 Background Thread 0"));
        assert!(!is_driver_thread("Game Render Thread"));
        assert!(!is_driver_thread("Background Thread"));
    }

    #[test]
    fn selects_exactly_the_requested_number_of_free_processors() {
        assert_eq!(processors(0xFF, 0, 2), 0xC0);
        assert_eq!(processors(0xFF_FFFF, 0xFFF, 4), 0xF0_0000);
        assert_eq!(processors(0xFF, 0x0F, 2), 0xC0);
        assert_eq!(processors(0b1010_1010, 0, 2), 0b1010_0000);
        assert_eq!(processors(0b1010_1010, 0b0010_1010, 2), 0b1010_0000);
        assert_eq!(processors(0b11, 0, 6), 0b11);
    }
}