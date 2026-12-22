//! Per-cache inter-process locks for game runs and offline pipeline preloads.
//!
//! The controller lock prevents two launchers from deleting/overwriting the
//! same progress file. The runtime lock also lives in each batch child, so a
//! game cannot start if its preload parent is closed while a child is active.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};

const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_ABANDONED: u32 = 0x0000_0080;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

#[derive(Clone, Copy, Debug)]
pub(crate) enum LockKind {
    Controller,
    Runtime,
}

pub(crate) struct CacheLock {
    handle: HANDLE,
}

fn pipeline_cache_directory() -> Result<PathBuf> {
    let cfg = larp_core::Config::load()?;
    let override_path = std::env::var_os("LARP_PIPELINE_CACHE_DIR");
    match larp_core::config::pipelines_override(override_path.as_deref(), None) {
        Some((dir, _)) => larp_core::config::cache_dir_at(&dir)
            .with_context(|| format!("using pipeline cache {}", dir.display())),
        None => cfg.cache_subdir("pipelines"),
    }
}

pub(crate) fn acquire(kind: LockKind) -> Result<CacheLock> {
    let directory = pipeline_cache_directory()?;
    let normalized = directory
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let digest = blake3::hash(normalized.as_bytes()).to_hex().to_string();
    let scope = match kind {
        LockKind::Controller => "controller",
        LockKind::Runtime => "runtime",
    };
    let name = format!("Local\\LarpPipelineCache-{scope}-{}", &digest[..24]);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: null security attributes request the default ACL; the name is
    // valid, NUL-terminated UTF-16 and lives through the call.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if handle.is_null() {
        let error = unsafe { GetLastError() };
        bail!("Could not create the LARP pipeline-cache mutex (Win32 error {error}).");
    }

    // SAFETY: handle is a valid mutex handle returned by CreateMutexW.
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    if waited != WAIT_OBJECT_0 && waited != WAIT_ABANDONED {
        // SAFETY: no ownership was acquired, so only close the handle.
        unsafe { CloseHandle(handle) };
        if waited == WAIT_TIMEOUT {
            bail!(
                "Another LARP game or offline-preload process is already using this pipeline cache ({}). Close it before starting another operation.",
                directory.display()
            );
        }
        let error = unsafe { GetLastError() };
        bail!("Could not acquire the LARP pipeline-cache mutex (wait={waited}, Win32 error {error}).");
    }

    Ok(CacheLock { handle })
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        // SAFETY: this thread acquired the mutex in acquire; both calls use
        // the live handle owned by this guard.
        unsafe {
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}
