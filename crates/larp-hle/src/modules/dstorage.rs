//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination, an address (a request whose destination is physical pages
//! fails, [`execute`]). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A BCPack request from a file is served from the decoded-result store
//! when it holds the same request's bytes, and its decoded bytes are kept
//! there when not ([`store`]); every other request is decoded.
//! Diagnostics builds count the requests and their time ([`stats`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use larp_formats::bcpack::{self, Tables};
use larp_gpu::mips::Destination;

mod destinations;
mod inflate_cache;
mod memory_pressure;
mod prefetch;
mod scratch;
mod stats;
mod store;

use stats::{Phase, Served, Stamp};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let seeks = seek_penalty(&file);
    tracing::debug!(path = name, iid = iid_text(iid), seek_penalty = ?seeks, "dstorage: file opened");
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, seeks, id));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::debug!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray::new(capacity as usize, fifo_ordering()),
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::debug!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::new(desc.priority, desc.capacity, lanes.fifo_ordering);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id }),
    )
}

fn staging_override() -> Option<u64> {
    static BYTES: OnceLock<Option<u64>> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("LARP_DSTORAGE_STAGING_MB")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_STAGING_MB"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|mb| mb.clamp(16, 512) << 20)
    })
}

/// Conservative staging floor from installed physical RAM. It raises the
/// console's 32 MiB request only on PCs with room for concurrent decode work.
fn staging_floor(ram_gib: Option<u64>) -> u64 {
    match ram_gib {
        Some(gb) if gb >= 20 => 128 << 20,
        Some(gb) if gb >= 14 => 64 << 20,
        Some(_) | None => STAGING,
    }
}

fn effective_staging(requested: u64, ram_gib: Option<u64>, override_bytes: Option<u64>) -> u64 {
    override_bytes.unwrap_or_else(|| requested.max(staging_floor(ram_gib)))
}

/// The title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    let effective = effective_staging(u64::from(size), total_ram_gib(), staging_override());
    tracing::debug!(requested = size, effective, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = effective;
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

static NEXT_FILE_GENERATION: AtomicU64 = AtomicU64::new(1);

struct File {
    /// A unique generation per open handle, so closing/reopening a path never
    /// reuses decoded bytes from an earlier file object.
    generation: u64,
    file: std::fs::File,
    /// Reused file mapping handle for bounded DirectStorage read-ahead hints.
    mapping: prefetch::Mapping,
    /// Handles the workers read through, reopened from `file` and given
    /// back after each read. A synchronous handle runs one read at a time,
    /// so workers sharing `file` would wait for each other's reads.
    readers: Mutex<Vec<std::fs::File>>,
    /// No more handles are opened: `file` is on a drive that seeks (or one
    /// the host can't tell), or the host refused to reopen it. Reads that
    /// find `readers` empty go through `file`, one at a time as before.
    no_readers: AtomicBool,
    /// What the decoded-result store knows it by (`None`: its size and
    /// time could not be read; nothing of it is stored).
    id: Option<store::FileId>,
}

impl File {
    /// `seeks`: whether the drive under `file` pays for seeks (`None`: the
    /// host can't tell). Reads go side by side only where it's known not to.
    fn new(file: std::fs::File, seeks: Option<bool>, id: Option<store::FileId>) -> Self {
        File {
            generation: NEXT_FILE_GENERATION.fetch_add(1, Ordering::Relaxed),
            file,
            mapping: prefetch::Mapping::default(),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(seeks != Some(false)),
            id,
        }
    }

    /// A handle of its own for one read: a returned one, else `file`
    /// reopened (`None` if the host refuses; read through `file` then).
    fn reader(&self) -> Option<std::fs::File> {
        if let Some(reader) = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_readers.load(Ordering::Relaxed) {
            return None;
        }
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
        const GENERIC_READ: u32 = 0x8000_0000;
        // SAFETY: `file` is an open handle; the new one is ours alone.
        let handle = unsafe { ReOpenFile(self.file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            if !self.no_readers.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %std::io::Error::last_os_error(), "dstorage: reopening a file failed");
            }
            return None;
        }
        // SAFETY: a handle we just opened and nobody else owns.
        Some(unsafe { std::fs::File::from_raw_handle(handle) })
    }
}

/// Whether the drive under `file` pays for seeks (a spinning disk), where
/// reads side by side could cost more seeks than they save. `None` if the
/// host can't tell.
fn seek_penalty(file: &std::fs::File) -> Option<bool> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFinalPathNameByHandleW, OPEN_EXISTING, VOLUME_NAME_GUID,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
        StorageDeviceSeekPenaltyProperty,
    };
    // `\\?\Volume{...}\the\path`: the volume is the part before the 4th `\`.
    let mut path = vec![0u16; 512];
    loop {
        // SAFETY: `path` holds `path.len()` characters.
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), path.len() as u32, VOLUME_NAME_GUID)
        } as usize;
        match n {
            0 => return None,
            n if n >= path.len() => path.resize(n + 1, 0),
            n => break path.truncate(n),
        }
    }
    let end = path.iter().enumerate().filter(|&(_, &c)| c == u16::from(b'\\')).nth(3)?.0;
    path.truncate(end);
    path.push(0);
    // SAFETY: a NUL-terminated path; no access is asked, only queries.
    let handle = unsafe {
        CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: a handle we just opened and nobody else owns; closed on drop.
    let volume = unsafe { std::fs::File::from_raw_handle(handle) };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut size = 0u32;
    // SAFETY: both buffers are the sizes passed; the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            (&raw mut answer).cast(),
            size_of_val(&answer) as u32,
            &mut size,
            std::ptr::null_mut(),
        )
    };
    (ok != 0 && size as usize >= size_of_val(&answer)).then_some(answer.IncursSeekPenalty)
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
    /// First-poll timestamps are allocated only for FIFO mode. Odd values
    /// identify a fresh pending generation; even values encode poll time.
    first_poll: Box<[AtomicU64]>,
}

impl StatusArray {
    fn new(capacity: usize, track_polls: bool) -> Self {
        let poll_count = if track_polls { capacity } else { 0 };
        Self {
            entries: (0..capacity).map(|_| AtomicI32::new(S_OK)).collect(),
            first_poll: (0..poll_count).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn begin(&self, index: usize) -> bool {
        let Some(entry) = self.entries.get(index) else { return false };
        if let Some(first) = self.first_poll.get(index) {
            static NEXT_POLL_TOKEN: AtomicU64 = AtomicU64::new(1);
            first.store(NEXT_POLL_TOKEN.fetch_add(2, Ordering::Relaxed), Ordering::Release);
        }
        entry.store(E_PENDING, Ordering::Release);
        true
    }

    fn result(&self, index: usize, now: impl FnOnce() -> u64) -> HRESULT {
        let Some(entry) = self.entries.get(index) else { return E_INVALIDARG };
        let first = self.first_poll.get(index);
        let token = first.map_or(0, |slot| slot.load(Ordering::Acquire));
        let result = entry.load(Ordering::Acquire);
        if result == E_PENDING && token != 0 && token & 1 == 1 && let Some(first) = first {
            let _ = first.compare_exchange(
                token,
                now().saturating_mul(2),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        result
    }

    fn first_poll(&self, index: usize) -> Option<u64> {
        let stamp = self.first_poll.get(index)?.load(Ordering::Relaxed);
        (stamp != 0 && stamp & 1 == 0).then_some(stamp >> 1)
    }
}

fn poll_clock_us() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    1 + START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    unsafe { &*this }.state.result(index as usize, poll_clock_us)
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Current weighted scheduler: preserve its existing three priority classes.
const WEIGHTED_COST: [u64; 3] = [100, 10, 1];
/// FIFO mode's four priority classes, including real-time (priority 2).
const FIFO_COST: [u64; 4] = [1000, 100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;
/// Smaller reads may bypass a staging-blocked winner only this many times.
const MAX_HOL_BYPASS: usize = 4;
/// A polled synchronous real-time read may pass the FIFO head this many
/// consecutive times before the streaming ring gets its next turn.
const MAX_BARRIER_OVERRIDES: u8 = 3;

fn fifo_ordering_for(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        ["fifo", "1", "on", "true", "yes"]
            .iter()
            .any(|candidate| v.trim().eq_ignore_ascii_case(candidate))
    })
}

fn fifo_ordering() -> bool {
    static FIFO: OnceLock<bool> = OnceLock::new();
    *FIFO.get_or_init(|| fifo_ordering_for(std::env::var("LARP_DSTORAGE_ORDERING").ok().as_deref()))
}

fn lane_class(priority: i8, fifo: bool) -> usize {
    if fifo {
        priority.clamp(-1, 2).wrapping_add(1) as usize
    } else {
        priority.clamp(-1, 1).wrapping_add(1) as usize
    }
}

fn lane_order_key(
    class_clock: u64,
    class: usize,
    lane_clock: u64,
    seq: u64,
    fifo: bool,
) -> (u64, usize, u64, u64) {
    (class_clock, class, if fifo && class == 3 { 0 } else { lane_clock }, seq)
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    destinations: destinations::Destinations,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// FIFO mode separates title priority 2 into its own real-time class.
    fifo_ordering: bool,
    barrier_overrides: u8,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 4],
    now: u64,
    lane_now: [u64; 4],
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Number of times this lane's front was bypassed for staging space.
    bypasses: usize,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started (with when they
    /// were submitted, and their destination: [`Command::Read`]), status
    /// entries not written, reads running, and failures not yet reported.
    reads: VecDeque<(u64, QueuedRequest, Stamp, Option<Destination>)>,
    statuses: VecDeque<(u64, Status)>,
    /// Reads running, each with its destination range if it names an
    /// address ([`Request::address_destination`]).
    running: BTreeMap<u64, Option<(usize, usize)>>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    staging: u64,
    queued: Stamp,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: dwLength is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn total_ram_gib() -> Option<u64> {
    None
}

/// Keep the default streaming pool within the RAM shared with pipeline
/// compilation, staging and decode buffers. Explicit overrides still win.
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

fn dstorage_workers_for(ram_gib: Option<u64>, parallelism: usize) -> usize {
    parallelism.max(1).min(memory_cap(ram_gib))
}

/// On CPUs up to 12 logical processors, cap background texture-streaming
/// work at two workers by default. This leaves room for title recording,
/// render-list translation and the main thread during camera/asset bursts.
fn streaming_workers(base: usize, parallelism: usize) -> usize {
    if parallelism <= 12 { base.min(2) } else { base }
}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            let fifo = fifo_ordering();
            tracing::info!(
                ordering = if fifo { "fifo" } else { "weighted" },
                real_time_barrier = fifo,
                "dstorage: request ordering"
            );
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    destinations: Default::default(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: effective_staging(STAGING, total_ram_gib(), staging_override()),
                    starved: false,
                    fifo_ordering: fifo,
                    barrier_overrides: 0,
                    clock: [0; 4],
                    now: 0,
                    lane_now: [0; 4],
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get());
        let workers = std::env::var("LARP_DSTORAGE_WORKERS")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_WORKERS"))
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 64))
            .unwrap_or_else(|| {
                streaming_workers(dstorage_workers_for(total_ram_gib(), parallelism), parallelism)
            });
        let started = (0..workers)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(|| work(scheduler))
                    .is_ok()
            })
            .count();
        tracing::debug!(workers = started, "dstorage: workers");
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(stats::report);
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Keeps BCPack requests' decoded bytes in `dir` (a folder of the cache)
/// across runs ([`store`]).
pub fn use_cache(dir: std::path::PathBuf) {
    store::open(dir);
}

/// Requests waiting for a worker and running, over every queue.
#[cfg(feature = "diagnostics")]
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// Whether DirectStorage workers should yield to title simulation, rendering
/// and command-list recording. Background I/O and zlib/BCPack decoding are
/// below normal priority by default; set LARP_DSTORAGE_PRIORITY=normal (or 0)
/// to restore the previous normal-priority behavior.
#[cfg(any(windows, test))]
fn dstorage_worker_below_normal(asked: Option<&str>) -> bool {
    !asked.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "normal" | "0" | "off" | "false"
        )
    })
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        let requested = std::env::var("LARP_DSTORAGE_PRIORITY").ok();
        let priority = if dstorage_worker_below_normal(requested.as_deref()) {
            THREAD_PRIORITY_BELOW_NORMAL
        } else {
            THREAD_PRIORITY_NORMAL
        };
        // SAFETY: GetCurrentThread returns the pseudo-handle for this worker.
        if unsafe { SetThreadPriority(GetCurrentThread(), priority) } == 0 {
            let error = std::io::Error::last_os_error();
            tracing::warn!(priority, %error, "dstorage: could not set worker priority");
        } else {
            tracing::debug!(priority, "dstorage: worker priority set");
        }
    }
    let prefetch = !std::env::var("LARP_DSTORAGE_PREFETCH")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"));
    let mut lanes = scheduler.lock();
    loop {
        let Some(mut job) = lanes.start() else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        let next = if prefetch {
            lanes.lanes[&job.lane].reads.front().map(|r| r.1.request)
        } else {
            None
        };
        drop(lanes);
        stats::started(job.queued);
        let result = execute(&job.request, job.into.as_ref(), next.as_ref());
        // A read into a mip handle's transient buffer: its bytes are in
        // (or failed), and the buffer it completes is detiled and its copy
        // queued here, before the status entry after it is written
        // (`Lanes::finish`): a view the title writes after the status never
        // names a level whose copy is not queued. Its hold on the buffer's
        // memory goes with it.
        if let Some(into) = job.into.take() {
            larp_gpu::mips::landed(into, result.is_ok());
        }
        stats::finished(&job.request, *result.as_ref().unwrap_or(&Served::Failed));
        job.request.release_file();
        lanes = scheduler.lock();
        lanes.finish(&job, result.map(drop));
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

impl Lanes {
    /// Dispatch through the selected DirectStorage ordering policy.
    fn start(&mut self) -> Option<Job> {
        if self.fifo_ordering {
            self.start_fifo()
        } else {
            self.start_weighted()
        }
    }

    /// The existing weighted scheduler, unchanged for the current mode.
    fn start_weighted(&mut self) -> Option<Job> {
        let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty());
        let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
        let (_, _, id) = busy()
            .filter(|(_, l)| l.class == class)
            .filter_map(|(&id, l)| Some((l.clock, l.reads.front()?.0, id)))
            .min()?;
        let lane = self.lanes.get_mut(&id)?;
        let staging = staging_bytes(&lane.reads.front()?.1);
        if self.staged > 0 && self.staged + staging > self.staging {
            self.starved = true;
            stats::refused();
            return None;
        }
        let (seq, request, queued, into) = lane.reads.pop_front()?;
        lane.running.insert(seq, request.address_destination());
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * WEIGHTED_COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            into,
            staging,
            queued,
        })
    }

    /// Finds a real-time lane whose status is already being polled by the
    /// title. It can be a synchronous packfile read, unlike the streaming
    /// ring slots behind the FIFO barrier.
    fn polled_realtime(&self, winner: u64, fits: impl Fn(u64) -> bool) -> Option<u64> {
        self.lanes
            .iter()
            .filter_map(|(&id, lane)| {
                if lane.class != 3 || id == winner {
                    return None;
                }
                let (seq, request, ..) = lane.reads.front()?;
                let (barrier, status) = lane.statuses.front()?;
                if seq >= barrier || !fits(staging_bytes(request)) {
                    return None;
                }
                Some((status.first_poll()?, *seq, id))
            })
            .min()
            .map(|(_, _, id)| id)
    }

    /// FIFO scheduler:
    /// - class 3 (title priority 2) is ordered by global submission sequence;
    /// - a staging-blocked front can be bypassed at most four times;
    /// - synchronous real-time reads already being polled can pass the FIFO
    ///   head up to three consecutive times, then the stream gets a turn.
    fn start_fifo(&mut self) -> Option<Job> {
        let clock = self.clock;
        let staged = self.staged;
        let staging_limit = self.staging;
        let key = |lane: &Lane, seq: u64| {
            lane_order_key(clock[lane.class], lane.class, lane.clock, seq, true)
        };
        let fits = |bytes: u64| {
            staged == 0 || staged.saturating_add(bytes) <= staging_limit
        };

        // A lane at its bypass limit wins selection first, ensuring it can
        // resume as soon as enough staging is released.
        let ((can_bypass, _), winner, winner_bytes) = self
            .lanes
            .iter()
            .filter_map(|(&id, lane)| {
                let (seq, request, ..) = lane.reads.front()?;
                Some((
                    (lane.bypasses < MAX_HOL_BYPASS, key(lane, *seq)),
                    id,
                    staging_bytes(request),
                ))
            })
            .min_by_key(|(order, _, _)| *order)?;

        let ordinary = if fits(winner_bytes) {
            winner
        } else {
            let next = if can_bypass {
                self.lanes
                    .iter()
                    .filter_map(|(&id, lane)| {
                        let (seq, request, ..) = lane.reads.front()?;
                        fits(staging_bytes(request)).then_some((key(lane, *seq), id))
                    })
                    .min_by_key(|(order, _)| *order)
            } else {
                None
            };
            let Some((admitted, id)) = next else {
                self.starved = true;
                stats::refused();
                return None;
            };

            // Count only starts that genuinely bypassed an earlier,
            // staging-blocked front. Failed probes never consume allowance.
            for lane in self.lanes.values_mut() {
                if let Some((seq, ..)) = lane.reads.front()
                    && key(lane, *seq) < admitted
                {
                    lane.bypasses += 1;
                }
            }
            id
        };

        let mut id = ordinary;
        let mut arrival_floor = None;
        if ordinary == winner && self.lanes[&ordinary].class == 3 {
            if can_bypass
                && self.barrier_overrides < MAX_BARRIER_OVERRIDES
                && let Some(candidate) = self.polled_realtime(ordinary, fits)
            {
                id = candidate;
                arrival_floor = Some(self.lanes[&ordinary].clock);
                self.barrier_overrides += 1;
            } else {
                // A real-time FIFO winner has received its turn, including
                // when staging bypasses were exhausted; reset for next time.
                self.barrier_overrides = 0;
            }
        }

        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let (seq, request, queued, into) = lane.reads.pop_front()?;
        lane.bypasses = 0;
        let job_staging = staging_bytes(&request);
        lane.running.insert(seq, request.address_destination());
        self.staged += job_staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * FIFO_COST[class];
        self.lane_now[class] = arrival_floor.unwrap_or(lane.clock);
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            into,
            staging: job_staging,
            queued,
        })
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            if let Some(dest) = lane.running.remove(&job.seq) { self.destinations.remove(dest); }
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers (on the title's
    /// Submit, or because the queue fills).
    fn submit(&mut self, id: u64) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let now = Stamp::now();
        // Drain the pending commands but retain this lane's Vec capacity
        // for its next submission; repeated small submits otherwise allocate
        // and free a command buffer every time.
        for command in lane.unsubmitted.drain(..) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => lane.reads.push_back((seq, request, now, into)),
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
            }
        }
        lane.flush();
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16, fifo: bool) -> Lane {
        Lane {
            class: lane_class(priority, fifo),
            capacity: usize::from(capacity),
            clock: 0,
            bypasses: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeMap::new(),
            failures: BTreeMap::new(),
            closed: false,
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first_key_value().map(|r| *r.0)).any(|s| s < seq) {
                return;
            }
            let Some((_, status)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            stats::status_written(status.submitted);
        }
    }
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Plain file reads have a bounce buffer too;
/// zlib before BCPack also holds the inflated source alongside the input.
fn staging_bytes(request: &Request) -> u64 {
    let file = request.options & MEMORY_SOURCE == 0;
    let two_stages = request.options & ZLIB != 0 && request.options & BCPACK != 0;
    u64::from(file) * u64::from(request.source_size)
        + u64::from(two_stages) * u64::from(request.intermediate_size)
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    let mut dropped_requests = Vec::new();
    let mut dropped = Vec::new();
    for command in lane.unsubmitted.drain(..) {
        if let Command::Read(r, into) = command {
            destinations.remove(r.address_destination());
            dropped_requests.push(r);
            if let Some(into) = into {
                dropped.push(into);
            }
        }
    }
    for (_, r, _, into) in lane.reads.drain(..) {
        destinations.remove(r.address_destination());
        dropped_requests.push(r);
        if let Some(into) = into {
            dropped.push(into);
        }
    }
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
    drop(lanes);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers (such a request fails, [`execute`]).
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    _page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

impl Request {
    /// The range of title memory the read writes, if it names it by address
    /// (not with `PAGE_DESTINATION`).
    fn address_destination(&self) -> Option<(usize, usize)> {
        (self.options & PAGE_DESTINATION == 0).then_some((self.destination as usize, self.destination_size as usize))
    }

    /// The file object for a file-backed request. Memory sources and
    /// unsupported options never dereference `source`.
    fn file_source(&self) -> Option<*mut Instance<File>> {
        (self.options & !(ZLIB | BCPACK) == 0 && !self.source.is_null())
            .then(|| self.source.cast_mut().cast())
    }
}

/// A queued read pins its source file so the title may release its own
/// IDStorageFile reference immediately after enqueueing.
struct QueuedRequest {
    request: Request,
}

impl QueuedRequest {
    fn new(request: Request) -> Self {
        if let Some(file) = request.file_source() {
            add_ref_instance(file);
        }
        Self { request }
    }

    fn prefetch_next(&self, next: &Request) {
        let Some(file) = self.file_source() else {
            return;
        };
        // The next request can already have completed. Only prefetch the
        // next request on this same file, and only while the current pin lives.
        if next.file_source() != Some(file)
            || next.destination.is_null()
            || (next.options == 0 && next.source_size > next.destination_size)
        {
            return;
        }
        // SAFETY: this queued request holds the file reference until release_file.
        let entry = &unsafe { &*file }.state;
        // Don't issue read-ahead on a disk with seek penalties or an unknown
        // drive type; the 990 PRO / other SSD path is the intended fast case.
        if entry.no_readers.load(Ordering::Relaxed) {
            return;
        }
        let Some(id) = entry.id.as_ref() else {
            return;
        };
        if store::wanted(next, Some(id)).is_some_and(|wanted| wanted.may_be_cached()) {
            return;
        }
        entry.mapping.hint(&entry.file, id.size, next.offset, next.source_size);
    }

    /// Release outside the scheduler lock, before status completion is published.
    fn release_file(&mut self) {
        if let Some(file) = self.request.file_source() {
            self.request.source = std::ptr::null();
            release(file);
        }
    }
}

impl Drop for QueuedRequest {
    fn drop(&mut self) {
        self.release_file();
    }
}

impl std::ops::Deref for QueuedRequest {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// Whether a read the layer serves, enqueued and not finished or dropped,
/// writes title memory in `[at, at + len)` by address: the streaming
/// allocator's question before it hands a released block out again
/// (`larp_gpu::pager` `install`).
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    let Some(scheduler) = scheduler() else {
        return false;
    };
    scheduler.lock().destinations.meets(at, len)
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
/// The destination is physical pages: the title's streaming pager's pool
/// named its pages so, and it does not run (`larp_gpu::pager`), so every
/// read names its destination by address. A request with it fails, said
/// once ([`execute`]).
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

enum Command {
    /// A read, with where its address destination lies, asked at its
    /// enqueue (`larp_gpu::mips::destination`; none for page
    /// destinations): from then on the request names that memory, and one
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`larp_gpu::mips::landed`) or is dropped
    /// unrun (a queue closed).
    Read(QueuedRequest, Option<Destination>),
    Status(Status),
}


/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// When the title submitted it.
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    fn first_poll(&self) -> Option<u64> {
        // SAFETY: this status owns a reference to its array.
        unsafe { &*self.array }.state.first_poll(self.index as usize)
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let into = request
        .address_destination()
        .map(|(at, len)| larp_gpu::mips::destination(at, len));
    queue(this, Command::Read(QueuedRequest::new(request), into));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(state) = (unsafe { array.as_ref() }).map(|a| &a.state) else {
        return;
    };
    if !state.begin(index as usize) {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    }
    add_ref_instance(array);
    queue(
        this,
        Command::Status(Status {
            array,
            index,
            submitted: Stamp::now(),
        }),
    );
}

/// Adds a command to the queue; blocks while the queue is full. A queue's
/// requests start at the title's Submit and not before.
///
/// The title fills a batch of up to 4,095 requests into a queue of 4,159
/// (`g_xmem_stream_batch_request_limit` 4095, set by sub_1428CB7D0; the
/// queue line in the log says its capacity) and only at its own Submit
/// (`xmem_pager_submit_vfn` 0x1400E88F0) makes their destinations: first
/// `xmem_pager_flush` 0x140F2C470 maps the batch's pages in its CPU window
/// (`XMemMapPhysicalPagesScatter`) and its GPU window (the page-mapping
/// copies) and writes each mapped page's physical frame into
/// `g_xmem_pager_page_frames` (`xmem_pager_set_page_frame` 0x1455AA6A0,
/// called only there), the array a page-destination request names; then
/// it enqueues the status entry and submits. A request started before
/// that reads the page array of the last mapping of those pages (no code
/// clears an entry when a page is unmapped: `xmem_pager_take_page_frame`
/// 0x14221BA60 leaves it) or zeros (`filled`), and an address destination
/// in the CPU window is written before its pages are mapped there: the
/// bytes go to the pages of the range's previous owner, and the pages the
/// title's resource gets keep what they held. The title sees the request
/// complete all the same and places the resource.
///
/// A queue submits on its own only when it is full and the title could
/// otherwise wait for room forever (never with the title's batches, which
/// fit).
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            return; // closed: dropped (a status releases its array)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with commands the title has not submitted: nothing would
        // ever make room. They go now.
        if !lane.unsubmitted.is_empty() {
            lanes.submit(id);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    let Lanes { lanes: queues, destinations, .. } = &mut *lanes;
    let Some(lane) = queues.get_mut(&id) else {
        return;
    };
    if let Command::Read(r, _) = &command { destinations.add(r.address_destination()); }
    lane.unsubmitted.push(command);
}

extern "system" fn submit(this: QueueRef) {
    let _zone = larp_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::trace!(commands = pending, "dstorage: submit");
    lanes.submit(id);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// Says why a request failed; its result.
fn fail(request: &Request, hr: HRESULT, why: &str) -> HRESULT {
    tracing::warn!(
        options = format_args!("{:#x}", request.options),
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        intermediate_size = request.intermediate_size,
        tag = request.tag,
        name = text(request.name),
        hr = format_args!("{:#010x}", hr as u32),
        "dstorage: request failed: {why}"
    );
    hr
}

/// A decoded working-set entry is only an optimization. If its read or
/// inflate fails, let the ordinary path retry the request before reporting
/// an error; the title destination has not been touched yet.
fn cached_inflate<T>(cached: Option<Result<T, HRESULT>>) -> Option<T> {
    match cached {
        Some(Ok(data)) => Some(data),
        Some(Err(hr)) => {
            tracing::debug!(
                hr = format_args!("{hr:#010x}"),
                "dstorage: decoded working-set attempt failed; retrying the ordinary read/decode path"
            );
            None
        }
        None => None,
    }
}

/// Reads, inflates and/or unpacks, and writes one request; how it was
/// served.
fn execute(request: &QueuedRequest, into: Option<&Destination>, next: Option<&Request>) -> Result<Served, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| fail(request, hr, why);
    if options & PAGE_DESTINATION != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                options = format_args!("{options:#x}"),
                destination_size = request.destination_size,
                name = text(request.name),
                "dstorage: requests that name their destination by physical pages are not supported: they fail \
                 with their destinations unwritten"
            );
        });
        return Err(E_NOTIMPL);
    }
    if options & !(ZLIB | BCPACK | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    // Reuse ordinary zlib output for recently requested camera/texture blocks.
    // The cache only serves pure zlib requests and is capped by detected RAM.
    if let Some(data) = cached_inflate(inflate_cache::serve(request)) {
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..data.len()].copy_from_slice(&data);
                Ok(data.len())
            })
        })?;
        return Ok(Served::Decoded);
    }
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        if !matches!(into, Some(Destination::Title | Destination::Buffer(_))) {
            return Err(fail(E_INVALIDARG, "copying"));
        }
        // A file read into a title address is the kernel's write, and the
        // kernel does not fault into the GPU side's guard: a block guarded
        // again between `kernel_write_begins` and the read (the guard over all
        // the views of a page protects other views from other threads) made
        // the read fail with ERROR_INVALID_USER_BUFFER, and the title stops
        // at the failed request (runs amd-C and amd-C2, seconds after the
        // world's first frame). It is read beside and copied in: our copy
        // faults into the guard like the title's own writes.
        // Opening title pages before file I/O leaves them exposed throughout
        // the disk wait, and reports a write even if no bytes could be read.
        let bytes = if options & MEMORY_SOURCE == 0 {
            let mut data = scratch::Scratch::read(size)
                .map_err(|_| fail(E_OUTOFMEMORY, "allocating plain source"))?;
            read_into(request, &mut data).map_err(|hr| fail(hr, "reading the plain source"))?;
            Some(data)
        } else { None };
        return stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                if let Some(data) = &bytes { out.copy_from_slice(data); }
                else { read_into(request, out)?; }
                Ok(size)
            })
        })
        .map(|()| Served::Plain)
        .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    // The store: a BCPack request from a file it holds is written from
    // there, through the same destination path as a decode.
    let wanted = store::wanted(request, file_id(request));
    let stored = wanted.as_ref().and_then(|w| stats::timed(Phase::Store, || w.get()));
    if let (Some(wanted), Some(stored)) = (&wanted, stored) {
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = scratch::Scratch::intermediate(size)
                .map_err(|_| fail(E_OUTOFMEMORY, "allocating decoded verification buffer"))?;
            let n = unpacked_source(request, bc)
                .and_then(|source| unpack(request, bc, tables, &source, &mut decoded))
                .ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let n = bytes.len().min(size);
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })
        })?;
        return Ok(Served::Stored);
    }
    let source = unpacked_source(request, bc)?;
    if let Some(next) = next {
        request.prefetch_next(next);
    }
    let mut kept = None;
    stats::timed(Phase::Write, || {
        into_destination(request, into, size, |out| {
            let n = unpack(request, bc, tables, &source, out)?;
            if let Some(wanted) = &wanted {
                kept = stats::timed(Phase::Store, || wanted.keep(&out[..n]));
            }
            Ok(n)
        })
    })?;
    if let (Some(wanted), Some(kept)) = (wanted, kept) {
        wanted.put(kept);
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// The store's name for a request's file (none for a memory source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .id
        .as_ref()
}

/// A request's bytes: borrowed directly from title memory, or owned by a
/// reusable per-worker file/decompression buffer.
enum SourceBytes<'a> {
    Memory(&'a [u8]),
    Buffered(scratch::Scratch),
}

impl std::ops::Deref for SourceBytes<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::Buffered(bytes) => bytes,
        }
    }
}

/// A compressed request's source as the last stage takes it: read, and
/// with zlib before BCPack (the console's order) inflated.
fn unpacked_source(request: &Request, bc: u8) -> Result<SourceBytes<'_>, HRESULT> {
    let source = read_source(request).map_err(|hr| fail(request, hr, "reading the source"))?;
    if bc != 0 && request.options & ZLIB != 0 {
        let mut packed = scratch::Scratch::intermediate(request.intermediate_size as usize)
            .map_err(|_| fail(request, E_OUTOFMEMORY, "allocating zlib intermediate"))?;
        let n = inflate(&source, &mut packed).map_err(|hr| fail(request, hr, "zlib"))?;
        packed.truncate(n);
        return Ok(SourceBytes::Buffered(packed));
    }
    Ok(source)
}

/// The last stage into `out` (the destination's size): BCPack with
/// `tables`, else zlib. Returns the bytes it produced.
fn unpack(request: &Request, bc: u8, tables: Option<&Tables>, source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    match tables {
        Some(tables) => stats::timed(Phase::Unpack, || bcpack::decode(bc, source, out, tables))
            .map(|()| out.len())
            .map_err(|e| fail(request, INVALID_DATA, &e.to_string())),
        None => inflate(source, out).map_err(|hr| fail(request, hr, "zlib")),
    }
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || inflate_into(source, out))
}

/// Whether `libdeflate` is used for whole-buffer zlib decompression (default ON;
/// set `LARP_INFLATE=zlib` to fall back to `zlib-rs`).
fn use_libdeflate() -> bool {
    static USE: OnceLock<bool> = OnceLock::new();
    *USE.get_or_init(|| {
        let on = !matches!(
            std::env::var("LARP_INFLATE").as_deref().map(str::trim),
            Ok("zlib") | Ok("zlib-rs") | Ok("0")
        );
        if on {
            tracing::info!("dstorage: zlib streams inflated with libdeflate 1.27 (set LARP_INFLATE=zlib for zlib-rs)");
        }
        on
    })
}

fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    if use_libdeflate() {
        return inflate_libdeflate(source, out);
    }
    inflate_zlib(source, out).map_err(|_| INVALID_DATA)
}

thread_local! {
    static DECOMP: std::cell::RefCell<Option<larp_deflate::Decompressor>> =
        std::cell::RefCell::new(larp_deflate::Decompressor::new());
}

fn inflate_libdeflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    DECOMP.with_borrow_mut(|slot| {
        let Some(decompressor) = slot.as_mut() else {
            // The C decoder could not allocate its per-thread state. Keep the
            // request working with the original Rust decoder.
            return inflate_zlib(source, out).map_err(|_| INVALID_DATA);
        };
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        match decompressor.zlib(source, dest) {
            Ok(written) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: libdeflate zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The original streaming decoder remains available as a conservative fallback.
fn inflate_zlib(source: &[u8], out: &mut [u8]) -> Result<usize, &'static str> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib-rs stream");
                Err("invalid or incomplete zlib stream")
            }
        }
    })
}

#[cfg(test)]
mod inflate_compatibility_tests {
    use super::{INVALID_DATA, inflate_libdeflate, inflate_zlib};

    /// zlib-compressed `hello hello hello hello` followed by three padding bytes.
    const HELLO: [u8; 19] = [
        0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08,
        0xb1, 0x00, 0x00, 0x00,
    ];
    const EXPECTED: &[u8] = b"hello hello hello hello";

    #[test]
    fn both_decoders_accept_the_same_padded_stream() {
        let mut fast = [0u8; 32];
        let mut fallback = [0u8; 32];
        let fast_len = inflate_libdeflate(&HELLO, &mut fast).unwrap();
        let fallback_len = inflate_zlib(&HELLO, &mut fallback).unwrap();
        assert_eq!(fast_len, EXPECTED.len());
        assert_eq!(fallback_len, EXPECTED.len());
        assert_eq!(&fast[..fast_len], EXPECTED);
        assert_eq!(&fallback[..fallback_len], EXPECTED);
    }

    #[test]
    fn both_decoders_reject_bad_checksum_and_short_output() {
        let mut bad = HELLO;
        bad[15] ^= 1;
        let mut out = [0u8; 32];
        assert_eq!(inflate_libdeflate(&bad, &mut out), Err(INVALID_DATA));
        assert!(inflate_zlib(&bad, &mut out).is_err());
        let mut short_fast = [0u8; 22];
        let mut short_fallback = [0u8; 22];
        assert_eq!(inflate_libdeflate(&HELLO, &mut short_fast), Err(INVALID_DATA));
        assert!(inflate_zlib(&HELLO, &mut short_fallback).is_err());
    }
}
/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why}");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::trace!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables larp ships with.
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<SourceBytes<'_>, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(SourceBytes::Memory(bytes));
    }
    let mut bytes = scratch::Scratch::read(size)
        .map_err(|_| fail(request, E_OUTOFMEMORY, "allocating source"))?;
    read_into(request, &mut bytes)?;
    Ok(SourceBytes::Buffered(bytes))
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_from(request, out))
}

fn read_from(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let state = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let reader = state.reader();
    let file = reader.as_ref().unwrap_or(&state.file);
    let mut done = 0;
    let read = loop {
        if done == out.len() {
            break Ok(());
        }
        match file.seek_read(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => break Err(from_win32(&error)),
        }
    };
    if let Some(reader) = reader {
        state.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    read
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so the address is written in place.
/// `into` is where the destination lies, asked at the request's enqueue
/// ([`Command::Read`]). One inside a mip handle's transient buffer
/// (`larp_gpu::mips::read_into`) is the layer's own memory: written
/// there, with nothing announced. One that is a handle, or that runs past
/// such a buffer, is no memory to write: the request fails.
fn into_destination(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: into the destination");
    match into {
        Some(Destination::Title) => {}
        Some(Destination::Buffer(_)) => {
            // The held mip-read buffer is at least destination_size bytes.
            // A pooled block may contain bytes from an earlier read, so zero
            // the tail that this request did not decode before detiling sees it.
            let whole = request.destination_size as usize;
            // SAFETY: the request's hold keeps the full destination alive until it runs.
            let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), whole) };
            let written = fill(&mut out[..len])?;
            zero_rest(out, written);
            return Ok(());
        }
        // (None: a page destination, which `execute` fails before.)
        Some(Destination::Refused) | None => return Err(E_INVALIDARG),
    }
    // Opens the guarded blocks. `fill` writes from user mode (a file read is
    // read beside first, see `execute`), so a block guarded again meanwhile
    // faults into the guard instead of failing the write.
    larp_gpu::kernel_write_begins(request.destination as usize, len);
    // SAFETY: the title's destination holds `destination_size` bytes, at
    // least `len`, and nothing else writes it until completion.
    let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
    let done = fill(out);
    // The GPU side is told the bytes changed once they are in: `fill` reads
    // the file and decodes, and told before it a submission or a texture
    // drain that began meanwhile took the destination half written, with
    // nothing to tell it again. (After a failure too: part may be written.)
    larp_gpu::kernel_wrote(request.destination as usize, len);
    done.map(drop)
}

/// Fill any undecoded tail with zeros. The read buffer pool relies on
/// every byte being initialized before the mip detiler consumes the block.
fn zero_rest(out: &mut [u8], written: usize) {
    if let Some(rest) = out.get_mut(written..) {
        rest.fill(0);
    }
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod staging_budget_tests {
    use super::{STAGING, effective_staging, staging_floor};

    #[test]
    fn staging_floor_scales_without_forcing_large_pools_on_small_systems() {
        assert_eq!(staging_floor(Some(8)), STAGING);
        assert_eq!(staging_floor(Some(13)), STAGING);
        assert_eq!(staging_floor(Some(14)), 64 << 20);
        assert_eq!(staging_floor(Some(19)), 64 << 20);
        assert_eq!(staging_floor(Some(20)), 128 << 20);
        assert_eq!(staging_floor(None), STAGING);
    }

    #[test]
    fn explicit_staging_override_wins_over_the_adaptive_floor() {
        assert_eq!(effective_staging(STAGING, Some(32), Some(48 << 20)), 48 << 20);
        assert_eq!(effective_staging(STAGING, Some(8), None), STAGING);
        assert_eq!(effective_staging(96 << 20, Some(8), None), 96 << 20);
        assert_eq!(effective_staging(STAGING, Some(32), None), 128 << 20);
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn ordering_policy_defaults_to_weighted_and_accepts_fifo_aliases() {
        for value in [None, Some(""), Some("weighted"), Some("off"), Some("false"), Some("unknown")] {
            assert!(!fifo_ordering_for(value));
        }
        for value in [Some("fifo"), Some(" FIFO "), Some("1"), Some("on"), Some("true"), Some("yes")] {
            assert!(fifo_ordering_for(value));
        }
    }

    #[test]
    fn fifo_has_a_separate_real_time_class_but_weighted_keeps_existing_mapping() {
        assert_eq!(lane_class(-1, false), 0);
        assert_eq!(lane_class(0, false), 1);
        assert_eq!(lane_class(1, false), 2);
        assert_eq!(lane_class(2, false), 2);
        assert_eq!(lane_class(-1, true), 0);
        assert_eq!(lane_class(0, true), 1);
        assert_eq!(lane_class(1, true), 2);
        assert_eq!(lane_class(2, true), 3);
    }

    #[test]
    fn fifo_real_time_lanes_use_global_submission_sequence() {
        assert!(
            lane_order_key(0, 3, 900, 20, true) < lane_order_key(0, 3, 1, 21, true),
            "earlier real-time submission must remain ahead across lanes"
        );
        assert!(
            lane_order_key(0, 2, 1, 20, true) < lane_order_key(0, 2, 900, 21, true),
            "non-real-time lanes retain their weighted per-lane byte order"
        );
        assert!(
            lane_order_key(0, 3, 900, 20, false) > lane_order_key(0, 3, 1, 21, false),
            "weighted mode must not apply the FIFO tie-break"
        );
    }

    #[test]
    fn status_poll_tracking_is_opt_in_and_records_only_first_pending_poll() {
        let tracked = StatusArray::new(1, true);
        assert!(tracked.begin(0));
        assert_eq!(tracked.first_poll(0), None);
        assert_eq!(tracked.result(0, || 123), E_PENDING);
        assert_eq!(tracked.first_poll(0), Some(123));
        assert_eq!(tracked.result(0, || 456), E_PENDING);
        assert_eq!(tracked.first_poll(0), Some(123));

        let untracked = StatusArray::new(1, false);
        assert!(untracked.begin(0));
        assert_eq!(untracked.result(0, || unreachable!()), E_PENDING);
        assert_eq!(untracked.first_poll(0), None);
    }

    #[test]
    fn dstorage_workers_default_below_normal_and_allow_normal_override() {
        for asked in [None, Some(""), Some("below"), Some("1"), Some("unknown")] {
            assert!(dstorage_worker_below_normal(asked));
        }
        for asked in [Some("normal"), Some(" NORMAL "), Some("0"), Some("off"), Some("false")] {
            assert!(!dstorage_worker_below_normal(asked));
        }
    }

    /// Unknown methods on newer queue interfaces must land in a logging
    /// stub instead of jumping beyond our vtable.
    #[test]
    fn the_queue_table_has_room_after_its_2020_methods() {
        let table = &QUEUE_VTABLE.0;
        assert!(table.len() >= 16, "{} slots", table.len());
        let spares = &table[12..];
        assert!(spares.iter().all(|f| !f.is_null()));
        for (i, f) in spares.iter().enumerate() {
            assert!(!spares[..i].contains(f), "spare slot {} repeats", 12 + i);
        }
    }

    #[test]
    fn the_staging_gate_charges_plain_files_and_the_overlapping_decode_buffers() {
        let base = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 64 << 20,
            source: std::ptr::null(), offset: 0, source_size: 8 << 20, intermediate_size: 24 << 20,
            tag: 0, name: std::ptr::null(),
        };
        let size = |options| staging_bytes(&Request { options, ..base });
        assert_eq!(size(0) * 4, STAGING);
        assert_eq!(size(MEMORY_SOURCE), 0);
        assert_eq!(size(ZLIB), 8 << 20);
        assert_eq!(size(ZLIB | 2), STAGING);
        assert_eq!(size(MEMORY_SOURCE | ZLIB | 2), 24 << 20);
    }

    /// Workers reading one file at once each read through a handle of
    /// their own, which is kept for the next read.
    #[test]
    fn concurrent_reads_of_a_file_take_handles_of_their_own() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-readers-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            generation: NEXT_FILE_GENERATION.fetch_add(1, Ordering::Relaxed),
            file: std::fs::File::open(&path).unwrap(),
            mapping: prefetch::Mapping::default(),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            id: None,
        };
        let (mut a, mut b) = (state.reader().unwrap(), state.reader().unwrap());
        let handles = [state.file.as_raw_handle(), a.as_raw_handle(), b.as_raw_handle()];
        assert!(handles[0] != handles[1] && handles[0] != handles[2] && handles[1] != handles[2]);
        // Each its own file object (a duplicated handle would share one, and
        // its reads would still wait for each other): positions are apart.
        use std::io::Seek;
        a.seek(std::io::SeekFrom::Start(9)).unwrap();
        assert_eq!(b.stream_position().unwrap(), 0);
        state.readers.lock().unwrap().extend([a, b]);

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset: 40, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        let mut out = [0u8; 16];
        assert_eq!(read_from(&request, &mut out), Ok(()));
        assert_eq!(out[..], bytes[40..56]);
        let mut past = [0u8; 32];
        assert_eq!(read_from(&request, &mut past), Err(END_OF_FILE));
        // SAFETY: created above and not shared.
        assert_eq!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len(), 2);
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// Only a drive known not to seek reads side by side: one that seeks,
    /// or one the host can't tell, keeps reading through its one handle.
    #[test]
    fn only_a_drive_known_not_to_seek_reads_side_by_side() {
        let path = std::env::temp_dir().join(format!("larp-dstorage-seeks-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        for (seeks, side_by_side) in [(Some(false), true), (Some(true), false), (None, false)] {
            let state = File::new(std::fs::File::open(&path).unwrap(), seeks, None);
            assert_eq!(state.reader().is_some(), side_by_side, "{seeks:?}");
            let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
            let request = Request {
                options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
                source: file.cast_const(), offset: 8, source_size: 16, intermediate_size: 0, tag: 0,
                name: std::ptr::null(),
            };
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request, &mut out), Ok(()));
            assert_eq!(out[..], bytes[8..24]);
            // A reopened handle is kept for the next read; none is opened otherwise.
            // SAFETY: created above and not shared.
            let kept = unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().len();
            assert_eq!(kept, usize::from(side_by_side), "{seeks:?}");
            release::<File>(file.cast());
        }

        // The real query, through `open_file`: the file starts the way
        // `File::new` says for whatever this drive answers.
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut raw = std::ptr::null_mut();
        assert_eq!(open_file(std::ptr::null(), wide.as_ptr(), std::ptr::null(), &mut raw), 0);
        // SAFETY: just created and not shared.
        let state = &unsafe { &*raw.cast::<Instance<File>>() }.state;
        assert_eq!(state.no_readers.load(Ordering::Relaxed), seek_penalty(&state.file) != Some(false));
        release::<File>(raw.cast());
        std::fs::remove_file(&path).unwrap();
    }

    /// A file the host refuses to reopen (here: held without sharing)
    /// stops trying and reads through its own handle, to the end and past.
    #[test]
    fn a_file_that_cannot_be_reopened_reads_through_its_own_handle() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("larp-dstorage-unshared-{}", std::process::id()));
        let bytes: Vec<u8> = (0..64u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let state = File {
            generation: NEXT_FILE_GENERATION.fetch_add(1, Ordering::Relaxed),
            file: std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap(),
            mapping: prefetch::Mapping::default(),
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            id: None,
        };
        assert!(state.reader().is_none());
        assert!(state.no_readers.load(Ordering::Relaxed));

        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), state);
        let request = |offset| Request {
            options: 0, destination: std::ptr::null_mut(), _page_offset: 0, destination_size: 16,
            source: file.cast_const(), offset, source_size: 16, intermediate_size: 0, tag: 0,
            name: std::ptr::null(),
        };
        for _ in 0..2 {
            let mut out = [0u8; 16];
            assert_eq!(read_from(&request(48), &mut out), Ok(()));
            assert_eq!(out[..], bytes[48..64]);
            assert_eq!(read_from(&request(56), &mut out), Err(END_OF_FILE));
        }
        // SAFETY: created above and not shared.
        assert!(unsafe { &*file.cast::<Instance<File>>() }.state.readers.lock().unwrap().is_empty());
        release::<File>(file.cast());
        std::fs::remove_file(&path).unwrap();
    }

    fn queue_for_test() -> *mut Instance<Queue> {
        let desc = QueueDesc { source_type: 0, capacity: 8, priority: 0, name: std::ptr::null(), unknown: 1 };
        let mut raw = std::ptr::null_mut();
        assert_eq!(create_queue(std::ptr::null(), &desc, std::ptr::null(), &mut raw), S_OK);
        raw.cast()
    }

    #[test]
    fn cancelling_a_queue_leaves_an_overlapping_running_read_protected() {
        let (a, b) = (queue_for_test(), queue_for_test());
        let mut bytes = [0u8; 96];
        let source = [1u8; 32];
        let at = bytes.as_ptr() as usize;
        let r = Request {
            options: MEMORY_SOURCE, destination: bytes.as_mut_ptr().cast(), _page_offset: 0, destination_size: 32,
            source: source.as_ptr().cast(), offset: 0, source_size: 32, intermediate_size: 0, tag: 0, name: std::ptr::null(),
        };
        enqueue_request(a, &r);
        enqueue_request(b, &r);
        enqueue_request(b, &Request { destination: bytes[64..].as_mut_ptr().cast(), ..r });
        assert!(destination_in_flight(at + 64, 32));

        let scheduler = scheduler().unwrap();
        let job = {
            let mut lanes = scheduler.lock();
            // SAFETY: the test holds its newly created queue until `release`.
            let id = unsafe { (*a).state.id };
            lanes.submit(id);
            assert!(lanes.destinations.meets(at, 32));
            let job = lanes.start().expect("the submitted read");
            assert_eq!(job.lane, id);
            job
        };
        close(b);
        assert!(!destination_in_flight(at + 64, 32));
        assert!(destination_in_flight(at + 31, 1));
        scheduler.lock().finish(&job, Err(E_INVALIDARG));
        assert!(!destination_in_flight(at, 32));
        release(a);
        release(b);
    }
}

#[cfg(test)]
mod streaming_worker_tests {
    use super::*;

    #[test]
    fn memory_bounds_streaming_worker_defaults() {
        assert_eq!(dstorage_workers_for(Some(15), 32), 4);
        assert_eq!(dstorage_workers_for(Some(16), 32), 4);
        assert_eq!(dstorage_workers_for(Some(17), 32), 6);
        assert_eq!(dstorage_workers_for(Some(24), 32), 6);
        assert_eq!(dstorage_workers_for(Some(25), 32), 12);
        assert_eq!(dstorage_workers_for(None, 32), 8);
    }

    #[test]
    fn small_cpu_streaming_yields_to_render_threads() {
        assert_eq!(streaming_workers(12, 12), 2);
        assert_eq!(streaming_workers(4, 8), 2);
        assert_eq!(streaming_workers(1, 1), 1);
        assert_eq!(streaming_workers(2, 2), 2);
        assert_eq!(streaming_workers(12, 16), 12);
    }
}


#[cfg(test)]
mod zero_rest_tests {
    use super::zero_rest;

    #[test]
    fn zeroes_unwritten_destination_tail() {
        let mut bytes = [0xA5u8; 16];
        zero_rest(&mut bytes, 10);
        assert_eq!(&bytes[..10], &[0xA5; 10]);
        assert_eq!(&bytes[10..], &[0; 6]);
    }

    #[test]
    fn full_and_out_of_range_writes_do_not_modify_the_destination() {
        let mut bytes = [0xA5u8; 4];
        zero_rest(&mut bytes, 4);
        assert_eq!(bytes, [0xA5; 4]);
        zero_rest(&mut bytes, 9);
        assert_eq!(bytes, [0xA5; 4]);
    }
}



#[cfg(test)]
mod decoded_cache_fallback_tests {
    use super::{INVALID_DATA, cached_inflate};

    #[test]
    fn failed_cache_attempt_is_a_miss_not_a_request_failure() {
        assert_eq!(cached_inflate(Some(Ok(42u32))), Some(42));
        assert_eq!(cached_inflate::<u32>(Some(Err(INVALID_DATA))), None);
        assert_eq!(cached_inflate::<u32>(None), None);
    }
}
