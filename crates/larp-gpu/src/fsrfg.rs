//! AMD FSR frame generation: the second of [`crate::dlssfg`]'s two
//! generators, through AMD's runtime ([`crate::ffx`]), which runs the newest
//! version the card has (FSR 4's frame generation on the cards that have
//! it, else FSR 3.1's frame interpolation). It generates one frame to each
//! of the title's.
//!
//! By default it is driven by hand (`frame-interpolation-api.md`, "Dispatch
//! frame generation"): AMD's replacement swap chain is not made, since
//! [`crate::dlssfg`] shows and paces the pictures itself. The opt-in
//! `LARP_FSR_FG_PROXY=1` path instead lets AMD wrap and present the swap
//! chain while its callbacks record generation. In the direct path the
//! configuration and preparation name
//! `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY` (generation has
//! no flags), keeping the context off the swap chain, as AMD's sample does
//! where it has no replacement swap chain (`fsrapirendermodule.cpp`).
//!
//! A frame of the title's is given to it by three calls, in the order FSR 4
//! requires (`frame-interpolation-ml.md`, "Call order"): the configuration;
//! the preparation, with the frame's depth, motion vectors, jitter and camera,
//! as the title gives them to its own FidelityFX upscaler; and the generation,
//! with the title's picture in and the frame before it out. In the direct path
//! these are recorded on the graphics queue. With AMD's proxy, the runtime can
//! instead run optical flow and interpolation on async compute when the
//! RDNA4-gated context and per-frame configuration both allow it. The three
//! calls name one frame number, one more than the last frame's: any other step,
//! or a reset, starts the generation anew.
//!
//! The context is not thread-safe (`frame-interpolation-api.md`, "Thread
//! safety"): it is made, used and destroyed under [`crate::dlssfg`]'s lock
//! of its presenting side.
//!
//! DittoSR's frame generation is the same three calls on its runtime
//! ([`ffx::Library::Ditto`]), which makes a context of its own (no
//! swap chain) and answers its preparation and generation with its warp.
//! It takes FSR 3.1's preparation (`ffxDispatchDescFrameGenerationPrepare`),
//! not FSR 4's second one: the first's fields are the start of the second's,
//! so the same description is passed with the first's type, and the camera's
//! axes after them are not read.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_DESCRIPTOR_HANDLE, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R16G16B16A16_FLOAT};
use windows::core::Interface;

use crate::ffx::{self, Header, OK, Resource};

/// `FfxApiCreateContextFramegenerationFlags`.
const MOTION_VECTORS_AT_OUTPUT: u32 = 1 << 1;
const MOTION_VECTORS_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;
const HIGH_DYNAMIC_RANGE: u32 = 1 << 5;

/// `FFX_FRAMEGENERATION_FLAG_NO_SWAPCHAIN_CONTEXT_NOTIFY`.
const NO_SWAP_CHAIN: u32 = 1 << 3;

/// `FFX_FRAMEGENERATION_ENABLE_ASYNC_WORKLOAD_SUPPORT`: create a context
/// whose interpolation workloads may run on AMD's asynchronous compute queue.
const ASYNC_WORKLOAD_SUPPORT: u32 = 1 << 0;

/// `FFX_FRAMEGENERATION_VERSION`: the headers these descriptions are from
/// (4.0.2).
const HEADERS_VERSION: u32 = (4 << 22) | 2;

/// `FfxApiBackbufferTransferFunction`.
const TRANSFER_SRGB: u32 = 0;
const TRANSFER_SCRGB: u32 = 2;

/// `ffxCreateContextDescFrameGeneration`.
#[repr(C)]
struct CreateDesc {
    header: Header,
    flags: u32,
    display: [u32; 2],
    max_render: [u32; 2],
    format: u32,
}

/// `ffxCreateContextDescFrameGenerationVersion`.
#[repr(C)]
struct CreateVersion {
    header: Header,
    version: u32,
}

#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

/// Pins the AMD FSR frame-generation provider. Under the AMD swap-chain
/// proxy, prefer FSR Frame Generation 4.0.2 (the current Redstone release)
/// when the runtime offers it; 3.1 remains selectable through
/// LARP_FSR_FG_VERSION for rollback. Without the proxy, keep the runtime's
/// newest-version choice.
fn pinned_version(library: ffx::Library) -> Option<(u64, String)> {
    static PINNED: OnceLock<Option<(u64, String)>> = OnceLock::new();
    if library != ffx::Library::Amd {
        return None;
    }
    PINNED.get_or_init(|| {
        let asked = std::env::var("LARP_FSR_FG_VERSION")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("default"))
            .unwrap_or_else(|| if proxy_asked() { "4.0".to_owned() } else { String::new() });
        if asked.is_empty() {
            return None;
        }
        let offered = ffx::versions(library, ffx::CREATE_FRAMEGENERATION);
        let found = offered.iter().find(|(_, name)| name.contains(&asked)).cloned();
        match &found {
            Some((_, name)) => tracing::info!(
                asked,
                version = %name,
                "FSR frame generation: provider pinned by LARP_FSR_FG_VERSION"
            ),
            None => tracing::warn!(
                asked,
                offered = ?offered.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
                "FSR frame generation: requested provider is not offered; runtime default will be used"
            ),
        }
        found
    }).clone()
}

/// `ffxConfigureDescFrameGeneration`.
#[repr(C)]
struct Configure {
    header: Header,
    swap_chain: *mut c_void,
    present_callback: *const c_void,
    present_callback_context: *mut c_void,
    generation_callback: *const c_void,
    generation_callback_context: *mut c_void,
    enabled: bool,
    allow_async: bool,
    hudless: Resource,
    flags: u32,
    only_generated: bool,
    rect: [i32; 4],
    frame: u64,
}

/// `ffxDispatchDescFrameGenerationPrepareV2`.
#[repr(C)]
struct Prepare {
    header: Header,
    frame: u64,
    flags: u32,
    list: *mut c_void,
    render: [u32; 2],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    frame_ms: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov: f32,
    meters: f32,
    depth: Resource,
    vectors: Resource,
    position: [f32; 3],
    up: [f32; 3],
    right: [f32; 3],
    forward: [f32; 3],
}

/// `ffxDispatchDescFrameGeneration`.
#[repr(C)]
struct Generate {
    header: Header,
    list: *mut c_void,
    picture: Resource,
    outputs: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    frame: u64,
}

/// `FfxApiEffectMemoryUsage` and `ffxQueryDescFrameGenerationGetGPUMemoryUsage`.
#[repr(C)]
#[derive(Default)]
struct MemoryUsage {
    total: u64,
    aliasable: u64,
}

#[repr(C)]
struct MemoryQuery {
    header: Header,
    usage: *mut MemoryUsage,
}

// The headers' layouts on x64.
const _: () = {
    assert!(std::mem::size_of::<Resource>() == 48);
    assert!(std::mem::size_of::<CreateDesc>() == 40);
    assert!(std::mem::size_of::<Configure>() == 144);
    assert!(std::mem::size_of::<Prepare>() == 232);
    assert!(std::mem::size_of::<Generate>() == 312);
};

/// The context's creation flags for these inputs and pictures; a context
/// is made again when they change.
pub(crate) fn flags(depth_inverted: bool, vectors_jittered: bool, vectors_at_output: bool, picture: DXGI_FORMAT) -> u32 {
    let mut flags = 0;
    for (on, flag) in [
        (depth_inverted, DEPTH_INVERTED),
        (vectors_jittered, MOTION_VECTORS_JITTERED),
        (vectors_at_output, MOTION_VECTORS_AT_OUTPUT),
        (hdr(picture), HIGH_DYNAMIC_RANGE),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// The swap chain's colour space is left at DXGI's default, which for a
/// half-float picture is linear scRGB: the one picture format of ours that
/// is high dynamic range.
fn hdr(picture: DXGI_FORMAT) -> bool {
    picture == DXGI_FORMAT_R16G16B16A16_FLOAT
}

/// FidelityFX's D3D12 frame-generation swap-chain wrapper (SDK 4.0.0).
#[repr(C)]
struct WrapDx12 {
    header: Header,
    swap_chain: *mut *mut c_void,
    queue: *mut c_void,
}

#[repr(C)]
struct SwapChainVersion {
    header: Header,
    version: u32,
}

#[repr(C)]
struct SwapChainOverrideVersion {
    header: Header,
    id: u64,
}

#[repr(C)]
struct WaitForPresents {
    header: Header,
}

/// AMD's presentation path is opt-in while it is being validated. The
/// launcher leaves it unchecked by default; direct CLI runs require
/// LARP_FSR_FG_PROXY=1 explicitly.
pub(crate) fn proxy_asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| std::env::var("LARP_FSR_FG_PROXY").is_ok_and(|v| v.trim() == "1"))
}

/// FidelityFX's wrapper context, retained while AMD owns the swap chain.
static SWAP_CONTEXT: AtomicUsize = AtomicUsize::new(0);

/// Whether AMD's present callback currently owns the output-frame count.
/// While true, the callback is the authoritative source for both real and
/// generated pictures; the incoming title Present is only a submission.
static CALLBACKS_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn proxy() -> bool {
    SWAP_CONTEXT.load(Relaxed) != 0
}

pub(crate) fn callbacks_active() -> bool {
    CALLBACKS_ACTIVE.load(Relaxed)
}

/// Give the layer's swap chain to FidelityFX. AMD releases/replaces the
/// supplied swap chain; Err(None) means it consumed the original and the
/// caller must create a new ordinary swap chain.
pub(crate) fn wrap(
    swap_chain: windows::Win32::Graphics::Dxgi::IDXGISwapChain3,
    queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
) -> Result<
    windows::Win32::Graphics::Dxgi::IDXGISwapChain3,
    Option<windows::Win32::Graphics::Dxgi::IDXGISwapChain3>,
> {
    use windows::Win32::Graphics::Dxgi::{IDXGISwapChain3, IDXGISwapChain4};

    if !proxy_asked() || proxy() {
        return Err(Some(swap_chain));
    }
    let library = ffx::Library::Amd;
    let Some(api) = ffx::api(library) else {
        tracing::warn!("FSR frame generation: AMD swap-chain path requested but FidelityFX is not loaded");
        return Err(Some(swap_chain));
    };
    let Ok(four) = swap_chain.cast::<IDXGISwapChain4>() else {
        tracing::warn!("FSR frame generation: host swap chain does not expose IDXGISwapChain4");
        return Err(Some(swap_chain));
    };
    // DXGI permits the AMD replacement only after every reference to the
    // original swap chain for this HWND has been released.
    drop(swap_chain);

    let offered = ffx::versions(library, ffx::CREATE_FGSWAPCHAIN_WRAP_DX12);
    let wanted = std::env::var("LARP_FSR_SWAPCHAIN_VERSION").ok().filter(|v| !v.trim().is_empty());
    let preferred = match &wanted {
        Some(version) => offered.iter().find(|(_, name)| name.contains(version.trim())),
        // Prefer the current AMD swap-chain 4.0.0 provider on RDNA 4;
        // fall back to 3.1.7 when the runtime does not offer 4.x. Set
        // LARP_FSR_SWAPCHAIN_VERSION=3.1 to force the analytical path.
        None => offered
            .iter()
            .find(|(_, name)| name.starts_with('4'))
            .or_else(|| offered.iter().find(|(_, name)| name.starts_with('3'))),
    };
    tracing::info!(
        offered = ?offered.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
        selected = preferred.map_or("runtime default", |(_, name)| name.as_str()),
        "FSR frame generation: AMD swap-chain versions"
    );
    let mut raw = four.into_raw();
    let mut version = SwapChainVersion {
        header: Header::new(ffx::CREATE_FGSWAPCHAIN_VERSION_DX12),
        version: 4 << 22,
    };
    let mut override_version = SwapChainOverrideVersion {
        header: Header { kind: ffx::OVERRIDE_VERSION, next: &mut version.header },
        id: preferred.map_or(0, |(id, _)| *id),
    };
    let next = if preferred.is_some() {
        &mut override_version.header
    } else {
        &mut version.header
    };
    let mut desc = WrapDx12 {
        header: Header { kind: ffx::CREATE_FGSWAPCHAIN_WRAP_DX12, next },
        swap_chain: &mut raw,
        queue: queue.as_raw(),
    };
    let mut context: ffx::Context = std::ptr::null_mut();
    // SAFETY: descriptions live through the call; raw and queue are live.
    let result = unsafe { (api.create)(&mut context, &mut desc.header, std::ptr::null()) };
    if result != OK || context.is_null() || raw.is_null() {
        tracing::warn!(result, "FSR frame generation: AMD swap-chain wrapping failed; recreating a normal swap chain");
        return Err(None);
    }
    // The runtime returned the single reference to its replacement swap chain.
    let wrapped = unsafe { IDXGISwapChain4::from_raw(raw) };
    SWAP_CONTEXT.store(context as usize, Relaxed);
    let provider = ffx::provider(library, &mut context).unwrap_or_else(|| "?".to_owned());
    tracing::info!(provider, "FSR frame generation: AMD owns frame generation and presentation");
    wrapped.cast::<IDXGISwapChain3>().map_err(|_| None)
}

/// AMD's swap chain records generation on its own thread.
unsafe extern "C" fn generation_callback(params: *mut Header, context: *mut c_void) -> u32 {
    let Some(api) = ffx::api(ffx::Library::Amd) else { return ffx::ERROR };
    if params.is_null() {
        return ffx::ERROR;
    }
    // AMD's swap-chain callback receives ffxDispatchDescFrameGeneration.
    // It supplies one output resource per generated frame. Ask for the
    // selected multiplier, but never let the SDK read a null output slot.
    let dispatch = unsafe { &mut *params.cast::<Generate>() };
    let requested = crate::dlssfg::generated_each();
    let supplied = dispatch.outputs.iter()
        .take_while(|output| !output.resource.is_null())
        .count();
    let actual = callback_generation_count(requested, supplied);
    if actual == 0 {
        if requested == 0 {
            return OK;
        }
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::error!(
                requested,
                supplied,
                "FSR frame generation: the AMD swap-chain callback supplied no output textures"
            );
        }
        return ffx::ERROR;
    }
    if actual != requested {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                requested,
                supplied,
                actual,
                "FSR frame generation: the AMD swap-chain supplied fewer output textures than requested; using the safe lower multiplier"
            );
        }
    }
    dispatch.count = actual;
    let mut handle: ffx::Context = context;
    // SAFETY: the runtime supplies a live dispatch description and context.
    unsafe { (api.dispatch)(&mut handle, params) }
}

/// A frame's UI planes, copied before submission and kept apart from
/// later frames: AMD's presentation thread can consume several frames
/// asynchronously, including generated pictures of an earlier frame.
pub(crate) struct UiPlanes {
    pub planes: Vec<(ID3D12Resource, DXGI_FORMAT)>,
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
}

/// The swap chain may still be presenting earlier frames while the
/// title records newer ones. Keep the current frame and three preceding
/// snapshots as a small safety margin for the asynchronous callback queue.
const UI_FRAMES_RETAINED: u64 = 8;
static INTERFACES: std::sync::Mutex<BTreeMap<u64, Arc<UiPlanes>>> =
    std::sync::Mutex::new(BTreeMap::new());

fn set_interface(frame: u64, interface: UiPlanes) {
    let mut held = INTERFACES.lock().unwrap_or_else(|e| e.into_inner());
    let oldest = frame.saturating_sub(UI_FRAMES_RETAINED);
    held.retain(|&id, _| id >= oldest && id <= frame);
    held.insert(frame, Arc::new(interface));
}

fn interface_for(frame: u64) -> Option<Arc<UiPlanes>> {
    INTERFACES.lock().unwrap_or_else(|e| e.into_inner()).get(&frame).cloned()
}

fn clear_interfaces() {
    INTERFACES.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Optional FFX callback extension that describes the UI alpha convention.
const CALLBACK_PRESENT_PREMUL_ALPHA: u64 = 0x0002_000D;

#[repr(C)]
struct PresentPremulAlpha {
    header: Header,
    use_premul_alpha: bool,
}

/// FidelityFX present-callback description (192 bytes on x64). The alpha
/// convention is a versioned pNext extension, not an inline field.
#[repr(C)]
struct PresentParams {
    header: Header,
    device: *mut c_void,
    command_list: *mut c_void,
    current: Resource,
    current_ui: Resource,
    output: Resource,
    generated: bool,
    frame: u64,
}

fn callback_premultiplied_alpha(header: &Header) -> Option<bool> {
    let mut next = header.next;
    // The FFX runtime owns this versioned extension chain. Bound traversal
    // defensively in case a malformed chain is returned by a provider.
    for _ in 0..8 {
        if next.is_null() {
            break;
        }
        // SAFETY: FFX supplies a live pNext chain for the duration of this callback.
        let extension = unsafe { &*next };
        if extension.kind == CALLBACK_PRESENT_PREMUL_ALPHA {
            // SAFETY: the extension kind identifies this exact SDK structure.
            return Some(unsafe { &*next.cast::<PresentPremulAlpha>() }.use_premul_alpha);
        }
        next = extension.next;
    }
    None
}

/// Clamp to the three generated outputs supported by the FFX dispatch, and
/// never request more than the AMD swap-chain callback actually supplied.
fn callback_generation_count(requested: u32, supplied: usize) -> u32 {
    requested.min(3).min(supplied.min(3) as u32)
}

const _: () = {
    assert!(std::mem::size_of::<PresentParams>() == 192);
    assert!(std::mem::offset_of!(PresentParams, generated) == 176);
    assert!(std::mem::offset_of!(PresentParams, frame) == 184);
    assert!(std::mem::size_of::<PresentPremulAlpha>() == 24);
};

fn d3d12_state(state: u32) -> windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES {
    use windows::Win32::Graphics::Direct3D12::*;
    let mut out = D3D12_RESOURCE_STATE_COMMON.0;
    for (bit, d3d) in [
        (1 << 1, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        (1 << 2, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE),
        (1 << 3, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
        (1 << 4, D3D12_RESOURCE_STATE_COPY_SOURCE),
        (1 << 5, D3D12_RESOURCE_STATE_COPY_DEST),
        (1 << 6, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
        (1 << 8, D3D12_RESOURCE_STATE_RENDER_TARGET),
    ] {
        if state & bit != 0 { out |= d3d.0; }
    }
    D3D12_RESOURCE_STATES(out)
}

/// A private RTV ring: AMD invokes the callback on its own present thread,
/// so host thread-local RTV descriptors must not be used.
struct CallbackViews {
    heap: windows::Win32::Graphics::Direct3D12::ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    next: AtomicUsize,
    /// RTV descriptors are immutable per swap-chain resource. Reusing the
    /// same slot for a different back buffer while an AMD callback list is
    /// in flight can redirect an older list to the newer output.
    targets: std::sync::Mutex<HashMap<usize, usize>>,
}

const CALLBACK_VIEW_RING: usize = 256;

impl CallbackViews {
    fn target(
        &self,
        host: &crate::host::Host,
        output: &ID3D12Resource,
    ) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        use windows::Win32::Graphics::Direct3D12::*;
        let key = output.as_raw() as usize;
        let mut targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        let slot = if let Some(&slot) = targets.get(&key) {
            slot
        } else {
            let slot = self.next.fetch_add(1, Relaxed);
            if slot >= CALLBACK_VIEW_RING {
                tracing::warn!(
                    unique_outputs = targets.len(),
                    capacity = CALLBACK_VIEW_RING,
                    "FSR frame generation: callback RTV cache is full; this output will be copied without the UI"
                );
                return None;
            }
            let target = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + slot * self.step };
            // SAFETY: this descriptor slot is assigned once to this live
            // output resource and is not rewritten while command lists can
            // still refer to it.
            unsafe { host.device.CreateRenderTargetView(output, None, target) };
            targets.insert(key, slot);
            slot
        };
        Some(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + slot * self.step })
    }
}

fn callback_views(host: &crate::host::Host) -> Option<&'static CallbackViews> {
    use windows::Win32::Graphics::Direct3D12::*;
    static VIEWS: OnceLock<Option<CallbackViews>> = OnceLock::new();
    VIEWS.get_or_init(|| {
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: CALLBACK_VIEW_RING as u32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: creates a CPU-only RTV heap on the host device.
        let heap: ID3D12DescriptorHeap = unsafe { host.device.CreateDescriptorHeap(&desc) }.ok()?;
        // SAFETY: getters on the live heap/device.
        let start = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let step = unsafe { host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) } as usize;
        Some(CallbackViews {
            heap,
            start,
            step,
            next: AtomicUsize::new(0),
            targets: std::sync::Mutex::new(HashMap::new()),
        })
    }).as_ref()
}

fn count_proxy_picture() {
    // This is on AMD's output callback, once for every real and interpolated
    // back buffer. Keep the hot path atomic: a mutex here can serialize the
    // runtime's presentation thread with the title's rendering thread.
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    static REPORTED_WINDOW: AtomicU64 = AtomicU64::new(0);
    static REPORTED_TOTAL: AtomicU64 = AtomicU64::new(0);

    let start = START.get_or_init(std::time::Instant::now);
    let total = TOTAL.fetch_add(1, Relaxed) + 1;
    let window = start.elapsed().as_secs() / 5;
    if window == 0 {
        return;
    }
    let mut previous = REPORTED_WINDOW.load(Relaxed);
    while window > previous {
        match REPORTED_WINDOW.compare_exchange_weak(previous, window, Relaxed, Relaxed) {
            Ok(_) => {
                let before = REPORTED_TOTAL.swap(total, Relaxed);
                let seconds = (window - previous) as f64 * 5.0;
                tracing::info!(
                    "FSR frame generation: AMD swap chain finalized {:.1} real/generated pictures per second",
                    total.saturating_sub(before) as f64 / seconds
                );
                return;
            }
            Err(actual) => previous = actual,
        }
    }
}

/// Copies each real/generated picture to AMD's output buffer and draws the
/// interface over it, preventing the HUD from being interpolated/ghosted.
unsafe extern "C" fn present_callback(params: *mut PresentParams, _context: *mut c_void) -> u32 {
    use windows::Win32::Graphics::Direct3D12::*;
    let Some(host) = crate::host::host() else { return ffx::ERROR };
    // SAFETY: params and its COM pointers are borrowed for this callback.
    let p = unsafe { &*params };
    let (Some(list), Some(current), Some(output)) = (unsafe {
        (
            ID3D12GraphicsCommandList::from_raw_borrowed(&p.command_list),
            ID3D12Resource::from_raw_borrowed(&p.current.resource),
            ID3D12Resource::from_raw_borrowed(&p.output.resource),
        )
    }) else { return ffx::ERROR };
    let (current_state, output_state) = (d3d12_state(p.current.state), d3d12_state(p.output.state));
    // FFX's pNext alpha flag describes its optional currentUI input. It does
    // not describe our copied title display planes: those are already
    // premultiplied by the title's display-plane contract and must use ONE.
    let sdk_current_ui_premultiplied_alpha = callback_premultiplied_alpha(&p.header);
    // The callback may run after newer title frames have already been
    // recorded. Match the UI snapshot to AMD's frame ID; falling back to
    // the most recently written UI would freeze menu transitions or pair a
    // minimap with the wrong scene frame.
    let interface = interface_for(p.frame);
    if interface.is_some() {
        static MATCHED: AtomicU64 = AtomicU64::new(0);
        let n = MATCHED.fetch_add(1, Relaxed) + 1;
        if n == 1 {
            tracing::info!(frame = p.frame, "FSR frame generation: AMD present callback matched its frame-local UI snapshot");
        }
    } else {
        static MISSED: AtomicU64 = AtomicU64::new(0);
        let n = MISSED.fetch_add(1, Relaxed) + 1;
        if n <= 4 || n.is_power_of_two() {
            let held = INTERFACES.lock().unwrap_or_else(|e| e.into_inner());
            tracing::warn!(
                frame = p.frame,
                queued_oldest = held.keys().next().copied(),
                queued_newest = held.keys().next_back().copied(),
                "FSR frame generation: no UI snapshot for AMD's callback frame ID (said first four, then powers of two)"
            );
        }
    }
    let output_size = [p.output.description.width, p.output.description.height];
    let interface = interface.filter(|i| {
        if i.planes.is_empty() {
            return false;
        }
        if i.size != output_size {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    frame = p.frame,
                    ui = format_args!("{}x{}", i.size[0], i.size[1]),
                    output = format_args!("{}x{}", output_size[0], output_size[1]),
                    "FSR frame generation: the frame's UI snapshot does not match AMD's output size (said once)"
                );
            }
            return false;
        }
        true
    });
    let barrier = |resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
        (from != next).then(|| crate::host::transition(resource, from, next))
    };
    // Batch the source/output transitions into one call. This callback runs
    // for every real and generated output, so avoid several tiny barrier
    // submissions per picture on the RDNA4 present path.
    let mut before = Vec::with_capacity(2);
    if let Some(b) = barrier(current, current_state, D3D12_RESOURCE_STATE_COPY_SOURCE) { before.push(b); }
    if let Some(b) = barrier(output, output_state, D3D12_RESOURCE_STATE_COPY_DEST) { before.push(b); }
    if !before.is_empty() {
        // SAFETY: the runtime supplied an open list and both resources are live.
        unsafe { list.ResourceBarrier(&before) };
    }
    // SAFETY: the callback's list and resources are live until it returns.
    unsafe { list.CopyResource(output, current) };
    let mut last = D3D12_RESOURCE_STATE_COPY_DEST;
    if let (Some(interface), Some(views)) = (interface, callback_views(host)) {
        if let Some(target) = views.target(host, output) {
            if last != D3D12_RESOURCE_STATE_RENDER_TARGET {
                // SAFETY: the runtime supplied an open list and a live output.
                unsafe {
                    list.ResourceBarrier(&[crate::host::transition(
                        output,
                        last,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                    )]);
                }
            }
            last = D3D12_RESOURCE_STATE_RENDER_TARGET;
            let _keep_heap_alive = &views.heap;
        let mut composed = 0u32;
        for (index, (plane, viewed)) in interface.planes.iter().enumerate() {
            if crate::planes::record_to_with_alpha(
                host,
                list,
                target,
                interface.size,
                interface.format,
                plane,
                *viewed,
                true,
                true,
            ) {
                composed += 1;
            } else {
                static FAILED: AtomicU64 = AtomicU64::new(0);
                let n = FAILED.fetch_add(1, Relaxed) + 1;
                if n <= 4 || n.is_power_of_two() {
                    tracing::warn!(
                        frame = p.frame,
                        index,
                        plane_format = viewed.0,
                        output_format = p.output.description.format,
                        source_alpha = "premultiplied",
                        "FSR frame generation: a display plane was not composited into the AMD output"
                    );
                }
            }
        }
        static COMPOSED: AtomicU64 = AtomicU64::new(0);
        let total = COMPOSED.fetch_add(u64::from(composed), Relaxed) + u64::from(composed);
        if total == u64::from(composed) {
            tracing::info!(
                frame = p.frame,
                ui_planes = interface.planes.len(),
                composed,
                source_alpha = "premultiplied",
                sdk_current_ui_premultiplied_alpha,
                current_ui_resource = !p.current_ui.resource.is_null(),
                output_size = format_args!("{}x{}", output_size[0], output_size[1]),
                "FSR frame generation: first successful UI-plane composition"
            );
        }
        } else {
            static RTV_CACHE_FULL: AtomicU64 = AtomicU64::new(0);
            let n = RTV_CACHE_FULL.fetch_add(1, Relaxed) + 1;
            if n <= 4 || n.is_power_of_two() {
                tracing::warn!(
                    frame = p.frame,
                    output = output.as_raw() as usize,
                    "FSR frame generation: no stable RTV slot for this swap-chain buffer; this output has no UI composition"
                );
            }
        }
    }
    let mut after = Vec::with_capacity(2);
    if let Some(b) = barrier(output, last, output_state) { after.push(b); }
    if let Some(b) = barrier(current, D3D12_RESOURCE_STATE_COPY_SOURCE, current_state) { after.push(b); }
    if !after.is_empty() {
        // SAFETY: the runtime supplied an open list and both resources are live.
        unsafe { list.ResourceBarrier(&after) };
    }
    // FSR's proxy presents both the title's real picture and its generated
    // pictures through this callback. Count every picture after its output
    // copy/composite was successfully recorded; separately mark generated
    // pictures so the F9 overlay can show both total output and the FG rate.
    // In proxy mode this callback is authoritative: the title's incoming
    // Present is a submission, not itself an output presentation.
    count_proxy_picture();
    crate::overlay::perf::presented();
    if p.generated {
        crate::overlay::perf::generated_presented();
    }
    OK
}

/// Why a frame-generation context must not be sent to the runtime:
/// empty dimensions, inputs larger than the pictures, or an unknown format.
fn unfit_context(size: [u32; 2], render: [u32; 2], format: u32) -> Option<String> {
    let [w, h] = size;
    let [rw, rh] = render;
    if w == 0 || h == 0 || rw == 0 || rh == 0 {
        return Some(format!("a size of nothing (pictures {w}x{h}, inputs {rw}x{rh})"));
    }
    if rw > w || rh > h {
        return Some(format!("inputs of {rw}x{rh}, larger than the pictures of {w}x{h}"));
    }
    if format == 0 {
        return Some("a picture format the runtime has no name for".to_owned());
    }
    None
}

/// Why a frame does not fit the context that was created for it. In
/// particular, depth and motion-vector resources must cover every input
/// pixel that the runtime will read.
fn unfit_frame(
    size: [u32; 2],
    max_render: [u32; 2],
    frame: [u32; 2],
    render: [u32; 2],
    depth: [u32; 2],
    vectors: [u32; 2],
    picture: [u32; 2],
    outputs: &[[u32; 2]],
) -> Option<String> {
    let fits = |inner: [u32; 2], outer: [u32; 2]| inner[0] <= outer[0] && inner[1] <= outer[1];
    let text = |dimensions: [u32; 2]| format!("{}x{}", dimensions[0], dimensions[1]);
    if outputs.is_empty() || outputs.len() > 3 || outputs.iter().any(|&output| output != size) {
        return Some(format!(
            "{} generated output(s) (expected one to three matching {}); frame {}, picture {}",
            outputs.len(), text(size), text(frame), text(picture)
        ));
    }
    if frame != size || picture != size {
        return Some(format!(
            "frame {} and picture {} given to a context made for {}",
            text(frame), text(picture), text(size)
        ));
    }
    if render[0] == 0 || render[1] == 0 || !fits(render, max_render) {
        return Some(format!(
            "inputs of {} given to a context made for {} at most",
            text(render), text(max_render)
        ));
    }
    if !fits(render, depth) || !fits(render, vectors) {
        return Some(format!(
            "inputs of {} in a depth texture of {} and a motion vector texture of {}",
            text(render), text(depth), text(vectors)
        ));
    }
    None
}

/// The width and height of a live D3D12 texture.
fn dims(texture: &ID3D12Resource) -> [u32; 2] {
    // SAFETY: the frame owns live resource references for the whole call.
    let desc = unsafe { texture.GetDesc() };
    [u32::try_from(desc.Width).unwrap_or(u32::MAX), desc.Height]
}

/// A frame generation context of the runtime's.
pub(crate) struct Context {
    /// The runtime that made it.
    library: ffx::Library,
    handle: ffx::Context,
    /// The display size and maximum input size this context was created for.
    size: [u32; 2],
    max_render: [u32; 2],
    /// The swap chain this context enabled AMD's callbacks on (0: none).
    configured_onto: AtomicUsize,
    /// The number of the next frame given to it.
    next: AtomicU64,
    /// Whether this context was created with async-compute support. This
    /// matches the flag passed to the runtime at context creation.
    async_workloads: bool,
    /// The version the runtime runs for it, as it names it.
    pub(crate) provider: String,
    /// The card memory it took, in bytes (0: not said).
    pub(crate) memory: u64,
}

// SAFETY: the runtime's handle, used under [`crate::dlssfg`]'s lock.
unsafe impl Send for Context {}
// SAFETY: as above.
unsafe impl Sync for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        let Some(api) = ffx::api(self.library) else { return };
        let onto = self.configured_onto.load(Relaxed);
        if onto != 0 {
            // Stop callbacks before destroying their context, then drain the
            // runtime's presents so none can still name our generation callback.
            let off = Configure {
                header: Header::new(ffx::CONFIGURE_FRAMEGENERATION),
                swap_chain: onto as *mut c_void,
                present_callback: std::ptr::null(),
                present_callback_context: std::ptr::null_mut(),
                generation_callback: std::ptr::null(),
                generation_callback_context: std::ptr::null_mut(),
                enabled: false,
                allow_async: false,
                hudless: Resource::NONE,
                flags: 0,
                only_generated: false,
                rect: [0; 4],
                frame: self.next.load(Relaxed),
            };
            // SAFETY: the context was created by this runtime.
            unsafe { (api.configure)(&mut self.handle, &off.header) };
            let mut swap = SWAP_CONTEXT.load(Relaxed) as ffx::Context;
            if !swap.is_null() {
                let wait = WaitForPresents { header: Header::new(ffx::DISPATCH_FGSWAPCHAIN_WAIT_FOR_PRESENTS_DX12) };
                // SAFETY: the swap-chain context lives for the process.
                unsafe { (api.dispatch)(&mut swap, &wait.header) };
            }
            // No callback can still be using these snapshots after the
            // runtime's present queue has drained.
            clear_interfaces();
            // The runtime has been told to stop callbacks and its pending
            // presents have been drained. The host may count incoming
            // Presents normally again.
            CALLBACKS_ACTIVE.store(false, Relaxed);
        }
        // Every list that named the context has run before the destroy.
        // SAFETY: a context the runtime made.
        let result = unsafe { (api.destroy)(&mut self.handle, std::ptr::null()) };
        if result != OK {
            tracing::warn!(result, generator = self.library.name(), "frame generation: the context could not be destroyed");
        }
    }
}

/// What one generation is given.
pub(crate) struct Frame<'a> {
    /// The swap chain the pictures are shown on.
    pub swap_chain: *mut c_void,
    /// Our copies of the frame's depth and motion vectors, in the state of
    /// a shader's read outside the pixel stage.
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    /// The title's picture, in the same state; and each generated output
    /// texture, in the state of unordered access. Each is left as it was.
    pub picture: &'a ID3D12Resource,
    pub outputs: &'a [ID3D12Resource],
    pub size: [u32; 2],
    pub format: DXGI_FORMAT,
    pub render: [u32; 2],
    /// As the title gives them to its upscaler: jitter in render pixels,
    /// the motion vectors' scale to pixels, the two plane distances in its
    /// order and the vertical field of view in radians.
    pub jitter: [f32; 2],
    pub vectors_scale: [f32; 2],
    pub planes: [f32; 2],
    pub fov: f32,
    pub frame_ms: f32,
    pub reset: bool,
    /// The camera in the world: its position and its unit axes.
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
    /// The colour without the interface (`crate::hudless`), read by the
    /// configuration; none: the input stays empty.
    pub hudless: Option<&'a ID3D12Resource>,
    /// Display/UI planes copied for this title frame. The AMD proxy takes
    /// immutable per-frame snapshots before its asynchronous present path.
    pub ui_planes: &'a [(ID3D12Resource, DXGI_FORMAT)],
    /// The output window's size and format (not necessarily the scene's
    /// render size/format), matching AMD's output swap-chain buffer.
    pub ui_size: [u32; 2],
    pub ui_format: DXGI_FORMAT,
}

impl Context {
    /// The runtime that made it.
    pub(crate) fn library(&self) -> ffx::Library {
        self.library
    }

    /// A context for pictures of `size` and `format`, from inputs of
    /// `render` at most, with creation `flags` ([`flags`]).
    pub(crate) fn make(
        library: ffx::Library,
        size: [u32; 2],
        format: DXGI_FORMAT,
        render: [u32; 2],
        flags: u32,
    ) -> Result<Context, String> {
        let api = ffx::api(library).ok_or("no FidelityFX runtime")?;
        if ffx::device_removed() {
            return Err("the host device is removed".to_owned());
        }
        if let Some(why) = unfit_context(size, render, ffx::surface_format(format)) {
            return Err(format!("the context is not asked for: {why}"));
        }
        // AMD documents async compute as an opt-in pair: the context must
        // advertise support and each frame's Configure must allow it. Keep
        // it to the verified RDNA4 proxy path; other cards and the direct
        // path retain the lower-memory synchronous mode.
        let async_requested = library == ffx::Library::Amd
            && proxy()
            && crate::perf_flags::is_rdna4()
            && crate::perf_flags::fsr_fg_async();
        // Make a fresh ABI chain for each attempt. The API header stays on
        // FFX 4.0.2; the override selects the implementation provider version.
        let create = |pin: Option<u64>, allow_async: bool| -> Result<(u32, ffx::Context), String> {
            let mut backend = ffx::backend().ok_or("no host device")?;
            let mut over = OverrideVersion {
                header: Header { kind: ffx::OVERRIDE_VERSION, next: &mut backend.header },
                id: pin.unwrap_or(0),
            };
            let after: *mut Header = if pin.is_some() {
                &mut over.header
            } else {
                &mut backend.header
            };
            let mut version = CreateVersion {
                header: Header { kind: ffx::CREATE_FRAMEGENERATION_VERSION, next: after },
                version: HEADERS_VERSION,
            };
            let mut desc = CreateDesc {
                header: Header { kind: ffx::CREATE_FRAMEGENERATION, next: &mut version.header },
                flags: flags | if allow_async { ASYNC_WORKLOAD_SUPPORT } else { 0 },
                display: size,
                max_render: render,
                format: ffx::surface_format(format),
            };
            let mut handle: ffx::Context = std::ptr::null_mut();
            // SAFETY: all chained descriptions live through the call.
            let result = unsafe { (api.create)(&mut handle, &mut desc.header, std::ptr::null()) };
            Ok((result, handle))
        };
        let pinned = pinned_version(library);
        let mut async_enabled = async_requested;
        let (mut result, mut handle) =
            create(pinned.as_ref().map(|(id, _)| *id), async_enabled)?;
        if (result != OK || handle.is_null()) && async_enabled {
            tracing::warn!(
                result,
                "FSR frame generation: async compute context was refused; retrying synchronously"
            );
            (result, handle) = create(pinned.as_ref().map(|(id, _)| *id), false)?;
            async_enabled = false;
        }
        if pinned.is_some() && (result != OK || handle.is_null()) {
            tracing::warn!(
                result,
                "FSR frame generation: pinned provider was refused; retrying with the runtime default"
            );
            (result, handle) = create(None, false)?;
            async_enabled = false;
        }
        if result != OK || handle.is_null() {
            return Err(format!("the context could not be made (FidelityFX {result})"));
        }
        tracing::info!(
            async_compute = async_enabled,
            "FSR frame generation: context workload mode"
        );
        // (DittoSR's own context answers no version query.)
        let provider = ffx::provider(library, &mut handle).unwrap_or_else(|| match library {
            ffx::Library::Amd => "?".to_owned(),
            ffx::Library::Ditto => "DittoSR".to_owned(),
        });
        let mut usage = MemoryUsage::default();
        let mut query = MemoryQuery { header: Header::new(ffx::QUERY_FRAMEGENERATION_GPU_MEMORY_USAGE), usage: &mut usage };
        // SAFETY: a context the runtime made; it writes the usage.
        let memory = if unsafe { (api.query)(&mut handle, &mut query.header) } == OK { usage.total } else { 0 };
        Ok(Context {
            library,
            handle,
            size,
            max_render: render,
            configured_onto: AtomicUsize::new(0),
            next: AtomicU64::new(0),
            async_workloads: async_enabled,
            provider,
            memory,
        })
    }

    /// Copies the UI planes into resources owned by this frame before
    /// AMD's asynchronous present callback can outlive the next title frame.
    fn snapshot_ui(list: &ID3D12GraphicsCommandList, frame: u64, f: &Frame) {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        };
        let requested_planes = f.ui_planes.len();
        let mut planes = Vec::with_capacity(requested_planes);
        let mut plane_descs = Vec::with_capacity(requested_planes);
        for (source, viewed) in f.ui_planes {
            // The source is dlssfg's frame-local plane copy in PIXEL_SHADER_RESOURCE.
            // Make a distinct texture for this AMD frame so a later menu/map
            // update cannot overwrite pixels still queued for presentation.
            let mut desc = unsafe { source.GetDesc() };
            plane_descs.push((desc.Width, desc.Height, desc.Format.0, viewed.0));
            desc.Alignment = 0;
            desc.Flags = D3D12_RESOURCE_FLAG_NONE;
            let Some(snapshot) = crate::dlssfg::texture(&desc, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE) else {
                tracing::warn!(
                    frame,
                    requested_planes,
                    copied_planes = planes.len(),
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    "FSR frame generation: could not allocate a per-frame UI snapshot"
                );
                continue;
            };
            // SAFETY: this is the open title-frame list; both resources are
            // live, and the source plane is in its documented rest state.
            unsafe {
                list.ResourceBarrier(&[
                    crate::host::transition(source, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    crate::host::transition(&snapshot, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST),
                ]);
                list.CopyResource(&snapshot, source);
                list.ResourceBarrier(&[
                    crate::host::transition(source, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                    crate::host::transition(&snapshot, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE),
                ]);
            }
            planes.push((snapshot, *viewed));
        }
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Relaxed) {
            tracing::info!(
                frame,
                requested_planes,
                copied_planes = planes.len(),
                ui_size = format_args!("{}x{}", f.ui_size[0], f.ui_size[1]),
                ui_format = f.ui_format.0,
                plane_descs = ?plane_descs,
                "FSR frame generation: first frame-local UI snapshot recorded"
            );
        }
        if requested_planes > 0 && planes.is_empty() {
            tracing::warn!(
                frame,
                requested_planes,
                "FSR frame generation: every UI plane snapshot allocation failed"
            );
        }
        set_interface(frame, UiPlanes { planes, size: f.ui_size, format: f.ui_format });
    }

    /// Records the generation of the frame before `f`'s picture on `list`;
    /// Err: the call that failed and its code.
    pub(crate) fn generate(&self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<(), String> {
        let api = ffx::api(self.library).ok_or("no FidelityFX runtime")?;
        if ffx::device_removed() {
            return Err("the host device is removed".to_owned());
        }
        if let Some(why) = unfit_frame(
            self.size,
            self.max_render,
            f.size,
            f.render,
            dims(f.depth),
            dims(f.vectors),
            dims(f.picture),
            &f.outputs.iter().map(dims).collect::<Vec<_>>(),
        ) {
            return Err(format!("the frame is not given to the context: {why}"));
        }
        let frame = self.next.fetch_add(1, Relaxed);
        let rect = [0, 0, f.size[0] as i32, f.size[1] as i32];
        let mut handle = self.handle;
        let onto = self.library == ffx::Library::Amd && proxy();
        let own_flags = if onto { 0 } else { NO_SWAP_CHAIN };
        if onto {
            Self::snapshot_ui(list, frame, f);
        }
        let configure = Configure {
            header: Header::new(ffx::CONFIGURE_FRAMEGENERATION),
            swap_chain: f.swap_chain,
            present_callback: if onto { present_callback as *const c_void } else { std::ptr::null() },
            present_callback_context: std::ptr::null_mut(),
            generation_callback: if onto { generation_callback as *const c_void } else { std::ptr::null() },
            generation_callback_context: if onto { self.handle } else { std::ptr::null_mut() },
            enabled: true,
            allow_async: self.async_workloads && onto,
            hudless: f.hudless.map_or(Resource::NONE, |t| ffx::resource(t, ffx::STATE_COMPUTE_READ)),
            flags: own_flags,
            only_generated: false,
            rect,
            frame,
        };
        if onto {
            self.configured_onto.store(f.swap_chain as usize, Relaxed);
        }
        // SAFETY: a context the runtime made and a description that lives
        // until the call returns.
        let result = unsafe { (api.configure)(&mut handle, &configure.header) };
        if result != OK {
            return Err(format!("configuring returned FidelityFX {result}"));
        }
        if onto {
            CALLBACKS_ACTIVE.store(true, Relaxed);
        }
        let prepare = Prepare {
            header: Header::new(match self.library {
                ffx::Library::Amd => ffx::DISPATCH_FRAMEGENERATION_PREPARE_V2,
                // The first preparation's fields: the start of this one
                // (module comment).
                ffx::Library::Ditto => ffx::DISPATCH_FRAMEGENERATION_PREPARE,
            }),
            frame,
            flags: own_flags,
            list: list.as_raw(),
            render: f.render,
            jitter: f.jitter,
            vectors_scale: f.vectors_scale.map(|v| if v == 0.0 { 1.0 } else { v }),
            frame_ms: f.frame_ms,
            reset: f.reset,
            near: f.planes[0],
            far: f.planes[1],
            fov: f.fov,
            // The FidelityFX SDK sample uses the neutral runtime unit.
            meters: 0.0,
            depth: ffx::resource(f.depth, ffx::STATE_COMPUTE_READ),
            vectors: ffx::resource(f.vectors, ffx::STATE_COMPUTE_READ),
            position: f.position,
            up: f.up,
            right: f.right,
            forward: f.forward,
        };
        // SAFETY: as above; an open list of ours and live textures.
        let result = unsafe { (api.dispatch)(&mut handle, &prepare.header) };
        if result != OK {
            return Err(format!("the preparation returned FidelityFX {result}"));
        }
        // AMD's wrapper owns generation and pacing. We only submit the
        // title's frame inputs; the callback records generation itself.
        if onto {
            return Ok(());
        }
        if f.outputs.is_empty() || f.outputs.len() > 3 {
            return Err(format!("the dispatch has {} output textures; expected one to three", f.outputs.len()));
        }
        let mut outputs = [Resource::NONE; 4];
        for (slot, output) in f.outputs.iter().enumerate() {
            outputs[slot] = ffx::resource(output, ffx::STATE_UNORDERED_ACCESS);
        }
        let hdr = hdr(f.format);
        let generate = Generate {
            header: Header::new(ffx::DISPATCH_FRAMEGENERATION),
            list: list.as_raw(),
            picture: ffx::resource(f.picture, ffx::STATE_COMPUTE_READ),
            outputs,
            count: f.outputs.len() as u32,
            reset: f.reset,
            // scRGB's 1.0 is 80 nits: a range of 0 to 80 leaves its values
            // as they are in the runtime's linear colour.
            transfer: if hdr { TRANSFER_SCRGB } else { TRANSFER_SRGB },
            luminance: if hdr { [0.0, 80.0] } else { [0.0, 0.0] },
            rect,
            frame,
        };
        // SAFETY: as above.
        let result = unsafe { (api.dispatch)(&mut handle, &generate.header) };
        if result != OK {
            return Err(format!("the generation returned FidelityFX {result}"));
        }
        Ok(())
    }
}


#[cfg(test)]
mod frame_validation_tests {
    use super::{unfit_context, unfit_frame};

    #[test]
    fn contexts_reject_empty_oversized_or_unknown_inputs() {
        assert_eq!(unfit_context([2560, 1440], [1712, 960], 10), None);
        assert_eq!(unfit_context([2560, 1440], [2560, 1440], 10), None);
        assert!(unfit_context([0, 1440], [1712, 960], 10).is_some());
        assert!(unfit_context([2560, 1440], [1712, 0], 10).is_some());
        assert!(unfit_context([1712, 960], [2560, 1440], 10).is_some());
        assert!(unfit_context([2560, 1440], [1712, 960], 0).is_some());
    }

    #[test]
    fn callback_count_respects_requested_and_available_outputs() {
        use super::callback_generation_count;
        assert_eq!(callback_generation_count(1, 1), 1);
        assert_eq!(callback_generation_count(2, 2), 2);
        assert_eq!(callback_generation_count(3, 3), 3);
        assert_eq!(callback_generation_count(4, 4), 3);
        assert_eq!(callback_generation_count(3, 1), 1);
        assert_eq!(callback_generation_count(2, 0), 0);
        assert_eq!(callback_generation_count(0, 3), 0);
    }

    #[test]
    fn frames_must_fit_the_context_and_backing_textures() {
        let (size, render) = ([2560, 1440], [1712, 960]);
        assert_eq!(unfit_frame(size, render, size, render, render, render, size, &[size]), None);
        assert_eq!(unfit_frame(size, render, size, render, size, size, size, &[size, size, size]), None);
        assert_eq!(unfit_frame(size, render, size, [1280, 720], render, render, size, &[size, size]), None);
        assert!(unfit_frame(size, render, [3840, 2160], render, render, render, size, &[size]).is_some());
        assert!(unfit_frame(size, render, size, render, render, render, size, &[]).is_some());
        assert!(unfit_frame(size, render, size, render, render, render, size, &[size, render]).is_some());
        assert!(unfit_frame(size, render, size, render, render, render, size, &[size; 4]).is_some());
        assert!(unfit_frame(size, render, size, [1968, 1104], size, size, size, &[size]).is_some());
        assert!(unfit_frame(size, render, size, [0, 960], render, render, size, &[size]).is_some());
        assert!(unfit_frame(size, render, size, render, [1280, 720], render, size, &[size]).is_some());
        assert!(unfit_frame(size, render, size, render, render, [1712, 720], size, &[size]).is_some());
    }
}
