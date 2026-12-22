//! Narrow AMD driver guard for D3D12 pipeline creation.
//!
//! Only the compiler's known near-null read fault is caught. Other faults
//! continue through Windows' normal exception handling. On non-MSVC builds,
//! other adapters and Wine the ordinary windows-rs calls are used unchanged.

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    D3D12_PIPELINE_STATE_STREAM_DESC, ID3D12Device, ID3D12Device2,
    ID3D12PipelineState,
};
use std::time::{Duration, Instant};

use windows::core::Result;

const SLOW_PSO_CREATE: Duration = Duration::from_millis(250);

fn report_slow_creation(name: &str, mode: &str, began: Instant) {
    let elapsed = began.elapsed();
    if elapsed >= SLOW_PSO_CREATE {
        tracing::warn!(
            pipeline = %name,
            kind = mode,
            driver_call_ms = elapsed.as_secs_f64() * 1e3,
            "D3D12 pipeline-state creation exceeded the slow-call threshold"
        );
    }
}

pub(crate) unsafe fn compute(
    device: &ID3D12Device,
    desc: &D3D12_COMPUTE_PIPELINE_STATE_DESC,
    name: &str,
    mode: &str,
) -> Result<ID3D12PipelineState> {
    let began = Instant::now();
    #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64"))]
    let result = if native::enabled() {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { native::compute(device, desc, name, mode) }
    } else {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { device.CreateComputePipelineState(desc) }
    };
    #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
    let result = {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { device.CreateComputePipelineState(desc) }
    };
    report_slow_creation(name, mode, began);
    result
}

pub(crate) unsafe fn graphics(
    device: &ID3D12Device,
    desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    name: &str,
    mode: &str,
) -> Result<ID3D12PipelineState> {
    let began = Instant::now();
    #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64"))]
    let result = if native::enabled() {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { native::graphics(device, desc, name, mode) }
    } else {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { device.CreateGraphicsPipelineState(desc) }
    };
    #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
    let result = {
        // SAFETY: the caller keeps the descriptor and its shader bytes alive.
        unsafe { device.CreateGraphicsPipelineState(desc) }
    };
    report_slow_creation(name, mode, began);
    result
}

pub(crate) unsafe fn stream(
    device: &ID3D12Device2,
    desc: &D3D12_PIPELINE_STATE_STREAM_DESC,
    name: &str,
    mode: &str,
) -> Result<ID3D12PipelineState> {
    let began = Instant::now();
    #[cfg(all(windows, target_env = "msvc", target_arch = "x86_64"))]
    let result = if native::enabled() {
        // SAFETY: the caller keeps the descriptor and its subobjects alive.
        unsafe { native::stream(device, desc, name, mode) }
    } else {
        // SAFETY: the caller keeps the descriptor and its subobjects alive.
        unsafe { device.CreatePipelineState(desc) }
    };
    #[cfg(not(all(windows, target_env = "msvc", target_arch = "x86_64")))]
    let result = {
        // SAFETY: the caller keeps the descriptor and its subobjects alive.
        unsafe { device.CreatePipelineState(desc) }
    };
    report_slow_creation(name, mode, began);
    result
}

#[cfg(all(windows, target_env = "msvc", target_arch = "x86_64"))]
mod native {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::{GUID, HRESULT, Interface, Type};

    fn policy(amd: bool, wine: bool, value: Option<&str>) -> bool {
        amd && !wine
            && !value.is_some_and(|v| {
                ["0", "off", "false"]
                    .iter()
                    .any(|s| v.trim().eq_ignore_ascii_case(s))
            })
    }

    pub(super) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            let amd = crate::host::host().is_some_and(|host| host.is_amd());
            let wine = crate::host::on_wine();
            let value = std::env::var("LARP_COMPILER_GUARD").ok();
            policy(amd, wine, value.as_deref())
        })
    }

    #[repr(C)]
    #[derive(Default)]
    struct Fault {
        instruction: usize,
        module_base: usize,
        read_address: usize,
    }

    unsafe extern "C" {
        fn larp_guard_compute(
            device: *mut c_void,
            desc: *const D3D12_COMPUTE_PIPELINE_STATE_DESC,
            iid: *const GUID,
            out: *mut *mut c_void,
            fault: *mut Fault,
        ) -> HRESULT;
        fn larp_guard_graphics(
            device: *mut c_void,
            desc: *const D3D12_GRAPHICS_PIPELINE_STATE_DESC,
            iid: *const GUID,
            out: *mut *mut c_void,
            fault: *mut Fault,
        ) -> HRESULT;
        fn larp_guard_stream(
            device: *mut c_void,
            desc: *const D3D12_PIPELINE_STATE_STREAM_DESC,
            iid: *const GUID,
            out: *mut *mut c_void,
            fault: *mut Fault,
        ) -> HRESULT;
    }

    pub(super) unsafe fn compute(
        device: &ID3D12Device,
        desc: &D3D12_COMPUTE_PIPELINE_STATE_DESC,
        name: &str,
        mode: &str,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let (hr, out, fault) = invoke(|iid, out, fault| unsafe {
            larp_guard_compute(device.as_raw(), desc, iid, out, fault)
        });
        report(name, mode, &fault);
        unsafe { finish(hr, out) }
    }

    pub(super) unsafe fn graphics(
        device: &ID3D12Device,
        desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
        name: &str,
        mode: &str,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let (hr, out, fault) = invoke(|iid, out, fault| unsafe {
            larp_guard_graphics(device.as_raw(), desc, iid, out, fault)
        });
        report(name, mode, &fault);
        unsafe { finish(hr, out) }
    }

    pub(super) unsafe fn stream(
        device: &ID3D12Device2,
        desc: &D3D12_PIPELINE_STATE_STREAM_DESC,
        name: &str,
        mode: &str,
    ) -> windows::core::Result<ID3D12PipelineState> {
        let (hr, out, fault) = invoke(|iid, out, fault| unsafe {
            larp_guard_stream(device.as_raw(), desc, iid, out, fault)
        });
        report(name, mode, &fault);
        unsafe { finish(hr, out) }
    }

    fn invoke(
        call: impl FnOnce(*const GUID, *mut *mut c_void, *mut Fault) -> HRESULT,
    ) -> (HRESULT, *mut c_void, Fault) {
        let mut fault = Fault::default();
        let mut out = std::ptr::null_mut();
        let hr = call(&ID3D12PipelineState::IID, &mut out, &mut fault);
        (hr, out, fault)
    }

    fn report(name: &str, mode: &str, fault: &Fault) {
        if fault.module_base != 0 {
            tracing::error!(
                mode,
                blob = name,
                at = %format_args!("amdxc64.dll+{:#x}", fault.instruction - fault.module_base),
                read = %format_args!("{:#x}", fault.read_address),
                "host pipeline: AMD compiler access violation caught by LARP_COMPILER_GUARD"
            );
        }
    }

    unsafe fn finish(hr: HRESULT, out: *mut c_void) -> windows::core::Result<ID3D12PipelineState> {
        hr.ok()?;
        // SAFETY: a successful call returned the requested pipeline interface.
        unsafe { ID3D12PipelineState::from_abi(out) }
    }

    #[cfg(test)]
    mod tests {
        use super::{finish, policy};

        #[test]
        fn compiler_guard_is_native_amd_only_and_can_be_disabled() {
            for value in [None, Some("1"), Some(" ON "), Some("true"), Some("unknown")] {
                assert!(policy(true, false, value));
                assert!(!policy(false, false, value));
                assert!(!policy(true, true, value));
            }
            for value in ["0", " Off ", "FALSE"] {
                assert!(!policy(true, false, Some(value)));
            }
        }

        #[test]
        fn compiler_guard_preserves_failed_hresult_without_a_pipeline() {
            use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_OUTOFMEMORY};
            for hr in [E_FAIL, E_INVALIDARG, E_OUTOFMEMORY] {
                // SAFETY: no output interface is required for a failure.
                let result = unsafe { finish(hr, std::ptr::null_mut()) };
                assert_eq!(result.unwrap_err().code(), hr);
            }
        }
    }
}
