//! Optional Blood implementation of the XMA inverse transform.
//!
//! The DLL is loaded once and kept resident until process exit. The Rust path
//! remains available whenever the DLL or its export cannot be loaded.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use super::Rotations;

type BloodImdctHalf = unsafe extern "C" fn(
    *const f32,
    usize,
    *mut f32,
    usize,
    f32,
    *mut f64,
    usize,
    *mut f64,
    usize,
    *const f64,
    usize,
    *const f64,
    usize,
    *const f64,
    usize,
    *const f64,
    usize,
    *const u16,
    usize,
    *const f64,
    usize,
    *const f64,
    usize,
) -> u32;

type FarProc = Option<unsafe extern "system" fn() -> isize>;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(path: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> FarProc;
    fn FreeLibrary(module: *mut c_void) -> i32;
}

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_BLOOD_IMDCT")
            .ok()
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on"
                )
            })
    })
}

type BloodWindowOverlap =
    unsafe extern "C" fn(*mut f32, usize, *const f32, usize) -> u32;

/// The module is intentionally held for process lifetime. Its address is
/// stored as usize so the cached API is Sync and can live in OnceLock.
struct BloodApi {
    _module: usize,
    imdct: Option<BloodImdctHalf>,
    window_overlap: Option<BloodWindowOverlap>,
}

fn load() -> Option<BloodApi> {
    let candidate = match std::env::var_os("LARP_BLOOD_DLL").filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .ok()?
            .parent()?
            .join("larp_blood.dll"),
    };
    let path = std::fs::canonicalize(candidate).ok()?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();

    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    if module.is_null() {
        return None;
    }

    // Exports are optional independently so a DLL built by an older revision
    // still provides IMDCT while the new overlap export falls back to Rust.
    let imdct = unsafe { GetProcAddress(module, b"larp_blood_imdct_half\0".as_ptr()) }
        .map(|symbol| unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, BloodImdctHalf>(symbol)
        });
    let window_overlap =
        unsafe { GetProcAddress(module, b"larp_blood_window_overlap\0".as_ptr()) }.map(
            |symbol| unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, BloodWindowOverlap>(
                    symbol,
                )
            },
        );

    if imdct.is_none() && window_overlap.is_none() {
        unsafe { FreeLibrary(module) };
        return None;
    }

    Some(BloodApi {
        _module: module as usize,
        imdct,
        window_overlap,
    })
}

fn api() -> Option<&'static BloodApi> {
    static API: OnceLock<Option<BloodApi>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

fn function() -> Option<BloodImdctHalf> {
    api()?.imdct
}

fn window_function() -> Option<BloodWindowOverlap> {
    api()?.window_overlap
}

pub(super) fn try_run(
    input: &[f32],
    output: &mut [f32],
    scale: f32,
    re: &mut [f64],
    im: &mut [f64],
    rotations: &Rotations,
) -> bool {
    let n = input.len();
    let m = n / 2;
    if !matches!(n, 128 | 256 | 512)
        || output.len() != n
        || re.len() != m
        || im.len() != m
        || rotations.pre_re.len() != m
        || rotations.pre_im.len() != m
        || rotations.post_re.len() != m
        || rotations.post_im.len() != m
        || rotations.reversed.len() != m
        || rotations.twiddle_re.len() != m - 1
        || rotations.twiddle_im.len() != m - 1
    {
        return false;
    }

    let Some(run) = function() else {
        return false;
    };

    // The exported Blood function validates every slice length again before
    // indexing. All slices remain exclusively borrowed for the duration.
    unsafe {
        run(
            input.as_ptr(),
            input.len(),
            output.as_mut_ptr(),
            output.len(),
            scale,
            re.as_mut_ptr(),
            re.len(),
            im.as_mut_ptr(),
            im.len(),
            rotations.pre_re.as_ptr(),
            rotations.pre_re.len(),
            rotations.pre_im.as_ptr(),
            rotations.pre_im.len(),
            rotations.post_re.as_ptr(),
            rotations.post_re.len(),
            rotations.post_im.as_ptr(),
            rotations.post_im.len(),
            rotations.reversed.as_ptr(),
            rotations.reversed.len(),
            rotations.twiddle_re.as_ptr(),
            rotations.twiddle_re.len(),
            rotations.twiddle_im.as_ptr(),
            rotations.twiddle_im.len(),
        ) == 1
    }
}

/// Runs the optional Blood window-overlap kernel; false keeps the Rust fallback.
pub(super) fn try_window_overlap(block: &mut [f32], window: &[f32]) -> bool {
    let n = block.len();
    if !matches!(n, 128 | 256 | 512) || window.len() != n {
        return false;
    }

    let Some(run) = window_function() else {
        return false;
    };

    // The exported Blood function revalidates both lengths before SIMD loads.
    unsafe { run(block.as_mut_ptr(), n, window.as_ptr(), window.len()) == 1 }
}
