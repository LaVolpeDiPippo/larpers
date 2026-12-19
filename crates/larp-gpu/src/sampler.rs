//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    fn host(&self) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        let aniso = self.mag >= 2 || self.min >= 2;
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            0x55
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(self.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(self.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(self.address[2] as i32),
            MipLODBias: self.bias,
            MaxAnisotropy: if aniso {
                self.anisotropy.clamp(1, 16)
            } else {
                1
            },
            ComparisonFunc: D3D12_COMPARISON_FUNC(self.compare.max(1) as i32),
            BorderColor: self.border,
            MinLOD: self.min_lod,
            // Without a mip filter the console samples mip 0 only.
            MaxLOD: if self.mip == 0 {
                self.min_lod
            } else {
                self.max_lod
            },
        }
    }
}


/// How the console's primary and secondary LOD bias combine on the host.
/// A negative secondary bias is the title's marker for textures that benefit
/// from the upscaler-aware adjustment.
fn level_bias_with_offset(first: f32, second: f32, offset: f32) -> f32 {
    const SECOND: (f32, f32) = (-2.0, 31.0 / 16.0);
    let number = |v: f32| if v.is_finite() { v } else { 0.0 };
    let second = number(second).clamp(SECOND.0, SECOND.1);
    let second = if second < 0.0 {
        (second + offset).min(0.0)
    } else {
        second
    };
    (number(first) + second).clamp(D3D12_MIP_LOD_BIAS_MIN, D3D12_MIP_LOD_BIAS_MAX)
}

fn level_bias(first: f32, second: f32) -> f32 {
    let number = |v: f32| if v.is_finite() { v } else { 0.0 };
    let second_clamped = number(second).clamp(-2.0, 31.0 / 16.0);
    let offset = if second_clamped < 0.0 {
        let configured = upscaler_bias_offset();
        if configured >= 0.0 { configured } else { auto_offset(second_clamped) }
    } else {
        0.0
    };
    level_bias_with_offset(first, second, offset)
}

/// Auto by default (-1.0); an explicit finite environment value is clamped to 0..=2.
static OFFSET_BITS: AtomicU32 = AtomicU32::new((-1.0_f32).to_bits());

fn upscaler_bias_offset() -> f32 {
    static FROM_ENV: std::sync::Once = std::sync::Once::new();
    FROM_ENV.call_once(|| {
        if let Some(value) = std::env::var("LARP_TEXTURE_BIAS").ok()
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|value| value.is_finite())
        {
            OFFSET_BITS.store(value.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
        }
    });
    f32::from_bits(OFFSET_BITS.load(Ordering::Relaxed))
}

const QUALITY_OFFSET: f32 = 0.58;

fn auto_offset_for_scale(scale: f32, second: f32) -> f32 {
    let x = if scale > 0.2 && scale <= 1.0 {
        -scale.log2()
    } else {
        (-(second + 1.0)).max(0.0)
    }
    .max(0.0);
    let value = if x <= 1.0 {
        x
    } else {
        1.0 + (x - 1.0) * (0.25 / 0.585)
    };
    ((value * 100.0).round() / 100.0).max(QUALITY_OFFSET)
}

fn auto_offset(second: f32) -> f32 {
    auto_offset_for_scale(crate::dlss::render_scale(), second)
}

static MARKED: Mutex<Option<HashMap<usize, [u32; 27]>>> = Mutex::new(None);
static HEAPS: Mutex<Vec<(usize, usize, ID3D12DescriptorHeap)>> = Mutex::new(Vec::new());

/// Registers a host sampler heap so later settings changes can safely rewrite
/// only descriptors that still belong to a live heap.
pub(crate) fn note_heap(heap: &ID3D12DescriptorHeap, start: usize, bytes: usize) {
    HEAPS.lock().unwrap_or_else(|e| e.into_inner()).push((start, start + bytes, heap.clone()));
}

/// Tracks the console sampler words when its negative secondary bias marks it
/// as an upscaler sampler. Ordinary samplers clear any stale marker at the slot.
pub(crate) fn written(at: usize, words: Option<&[u32; 27]>) {
    let marked = words.filter(|words| {
        let secondary = f32::from_bits(words[12]);
        secondary.is_finite() && secondary < 0.0
    });
    let mut tracked = MARKED.lock().unwrap_or_else(|e| e.into_inner());
    let tracked = tracked.get_or_insert_with(HashMap::new);
    match marked {
        Some(words) => { tracked.insert(at, *words); }
        None => { tracked.remove(&at); }
    }
}

/// Sets a fixed upscaler texture-bias offset (0..=2); a negative or non-finite
/// value restores automatic selection based on the effective render scale.
pub fn set_upscaler_bias(offset: f32) {
    let _ = upscaler_bias_offset();
    let value = if !offset.is_finite() || offset < 0.0 { -1.0 } else { offset.clamp(0.0, 2.0) };
    if OFFSET_BITS.swap(value.to_bits(), Ordering::Relaxed) != value.to_bits() {
        remake(value);
    }
}

/// Rewrites marked samplers when the upscaler's effective render scale changes.
pub(crate) fn render_scale_changed() {
    if upscaler_bias_offset() < 0.0 {
        remake(-1.0);
    }
}

fn remake(offset: f32) {
    let Some(host) = crate::host::host_if_initialized() else { return };
    let heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner());
    let marked = MARKED.lock().unwrap_or_else(|e| e.into_inner());
    let mut made = 0u64;
    for (&at, words) in marked.as_ref().into_iter().flat_map(|marked| marked.iter()) {
        if !heaps.iter().any(|(start, end, _)| (*start..*end).contains(&at)) {
            continue;
        }
        // SAFETY: this descriptor slot is inside a live sampler heap retained by HEAPS.
        unsafe {
            host.device.CreateSampler(&console(words), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: at });
        }
        made += 1;
    }
    tracing::info!(offset, samplers = made, "samplers: upscaler texture mip LOD bias updated");
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
pub(crate) fn console(words: &[u32; 27]) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: level_bias(f(11), f(12)),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host()
}


#[cfg(test)]
mod secondary_lod_bias_tests {
    use super::{QUALITY_OFFSET, auto_offset_for_scale, level_bias_with_offset};

    #[test]
    fn secondary_bias_is_combined_and_clamped_to_hardware_limits() {
        assert_eq!(level_bias_with_offset(0.0, -2.0, 0.0), -2.0);
        assert_eq!(level_bias_with_offset(0.5, -1.5, 0.0), -1.0);
        assert_eq!(level_bias_with_offset(0.0, -2.585, 0.0), -2.0);
        assert_eq!(level_bias_with_offset(0.0, 3.0, 0.0), 31.0 / 16.0);
        assert_eq!(level_bias_with_offset(f32::NAN, -2.0, 0.0), -2.0);
        assert_eq!(level_bias_with_offset(0.5, f32::INFINITY, 0.0), 0.5);
    }

    #[test]
    fn automatic_bias_tracks_resolution_scale_and_preserves_quality_floor() {
        assert_eq!(auto_offset_for_scale(1.0, -1.0), QUALITY_OFFSET);
        assert_eq!(auto_offset_for_scale(2.0 / 3.0, -1.585), QUALITY_OFFSET);
        assert_eq!(auto_offset_for_scale(0.5, -2.0), 1.0);
        assert_eq!(auto_offset_for_scale(1.0 / 3.0, -2.0), 1.25);
        let softened = level_bias_with_offset(0.0, -1.585, 0.58);
        assert!((softened - -1.005).abs() < 1e-5);
        assert_eq!(level_bias_with_offset(0.0, -0.5, 1.25), 0.0);
    }
}
