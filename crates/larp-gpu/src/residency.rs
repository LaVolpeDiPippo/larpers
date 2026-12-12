//! Asynchronous paging for committed, read-only textures.
//!
//! Read-only textures may be created with CREATE_NOT_RESIDENT and handed to
//! the D3D12 paging queue. Every host submission is gated by paging fences.
//! If the driver refuses the request, creation falls back to resident memory.
//! Placed resources retain the allocator's current residency policy.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

struct PagingFence {
    fence: ID3D12Fence,
    value: u64,
}

struct Pending {
    resource: ID3D12Resource,
    fence: ID3D12Fence,
    value: u64,
    waited: Vec<usize>,
}

struct Paging {
    free: Vec<PagingFence>,
    pending: Vec<Pending>,
}

// This fork uses one D3D12 device for the process lifetime.
static DEVICE: OnceLock<Option<ID3D12Device3>> = OnceLock::new();
static PAGING: Mutex<Paging> = Mutex::new(Paging { free: Vec::new(), pending: Vec::new() });
static PENDING: AtomicU64 = AtomicU64::new(0);
static ASYNC_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn texture_heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    let paging = DEVICE.get_or_init(|| {
        if !crate::perf_flags::async_resident() {
            return None;
        }
        device.cast::<ID3D12Device3>().map_err(|error| {
            tracing::info!(%error, "ID3D12Device3 unavailable; using synchronous texture residency");
        }).ok()
    });
    if paging.is_some() {
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
    } else {
        D3D12_HEAP_FLAG_NONE
    }
}

pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Some(Some(paging_device)) = DEVICE.get() else {
        return false;
    };

    // Driver creation/enqueue happens outside the paging lock.
    let free = paging().free.pop();
    let mut fence = match free {
        Some(fence) => fence,
        // SAFETY: plain D3D12 fence creation.
        None => match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => PagingFence { fence, value: 0 },
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        },
    };
    let value = fence.value + 1;
    // SAFETY: a live pageable and a fence owned by the paging queue.
    let asked = unsafe {
        paging_device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], &fence.fence, value)
    };
    let mut p = paging();
    if let Err(error) = asked {
        p.free.push(fence);
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(%error, "residency: EnqueueMakeResident refused; using synchronous allocation (said once)");
        }
        return false;
    }
    fence.value = value;
    p.pending.push(Pending {
        resource: resource.clone(),
        fence: fence.fence,
        value,
        waited: Vec::new(),
    });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

fn prune(p: &mut Paging, retired: &mut Vec<ID3D12Resource>) {
    let mut i = 0;
    while i < p.pending.len() {
        // SAFETY: plain query; u64::MAX denotes device removal.
        if unsafe { p.pending[i].fence.GetCompletedValue() } >= p.pending[i].value {
            let done = p.pending.swap_remove(i);
            retired.push(done.resource);
            p.free.push(PagingFence { fence: done.fence, value: done.value });
        } else {
            i += 1;
        }
    }
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

/// Insert GPU-side waits before our host lists can touch newly allocated textures.
pub(crate) fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    gate(queue);
    // SAFETY: callers submit closed lists and keep resources alive through
    // their host submission fence.
    unsafe { queue.ExecuteCommandLists(lists) };
}

fn gate(queue: &ID3D12CommandQueue) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = Vec::new();
    let key = queue.as_raw() as usize;
    let mut p = paging();
    prune(&mut p, &mut retired);
    let mut fallback = Vec::new();
    for entry in &mut p.pending {
        if entry.waited.contains(&key) {
            continue;
        }
        // SAFETY: this queue and a fence owned by this module.
        match unsafe { queue.Wait(&entry.fence, entry.value) } {
            Ok(()) => {
                entry.waited.push(key);
                ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                // Never submit a reference to memory that is still paging in.
                fallback.push((entry.fence.clone(), entry.value));
                static SAID: AtomicBool = AtomicBool::new(false);
                if !SAID.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "residency: queue wait refused; using CPU wait before submission (said once)");
                }
            }
        }
    }
    drop(p);
    for (fence, value) in fallback {
        wait_for(&fence, value);
    }
}


/// Before a descriptor is rewritten where a submitted list may already read
/// it: wait for this texture's pending residency transition. Queue-side waits
/// in `gate` protect newly submitted lists; this closes the in-place descriptor
/// update case where an older list already captured the descriptor slot.
pub(crate) fn settle(resource: &ID3D12Resource) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut retired = Vec::new();
    let key = resource.as_raw() as usize;
    let wait = {
        let mut p = paging();
        prune(&mut p, &mut retired);
        p.pending
            .iter()
            .find(|entry| entry.resource.as_raw() as usize == key)
            .map(|entry| (entry.fence.clone(), entry.value))
    };
    if let Some((fence, value)) = wait {
        ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        let _zone = larp_tracy::zone!("residency: descriptor waits for texture");
        wait_for(&fence, value);
    }
}

fn wait_for(fence: &ID3D12Fence, value: u64) {
    // SAFETY: null event waits synchronously. If SetEventOnCompletion fails,
    // poll until completion or device removal.
    unsafe {
        if fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default()).is_err() {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
}

#[allow(dead_code)]
pub(crate) fn async_counts() -> [u64; 4] {
    ASYNC_COUNTS.each_ref().map(|counter| counter.load(Ordering::Relaxed))
}
