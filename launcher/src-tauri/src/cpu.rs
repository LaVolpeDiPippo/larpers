//! Select the Zen 5 build only when the running CPU and the paired
//! executable prove that it is safe to do so. The normal larp.exe remains
//! the fallback on every other CPU, for development builds, and for stale
//! optimized binaries.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

pub const GENERAL: &str = "larp.exe";
pub const ZEN5: &str = "larp-znver5.exe";

/// Select the optimized sibling only for a supported Zen 5 CPU and a
/// matching build identity. A custom executable path is never substituted.
pub fn game_exe(configured: &Path) -> PathBuf {
    choose(configured, runs_zen5()).unwrap_or_else(|_| configured.to_path_buf())
}

/// Explains why the optimized binary was not selected, when this CPU supports
/// it and the configured executable is the standard larp.exe.
pub fn zen5_fallback(configured: &Path) -> Option<String> {
    choose(configured, runs_zen5()).err()
}

fn choose(configured: &Path, zen5: bool) -> Result<PathBuf, String> {
    let is_general = configured
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(GENERAL));
    if !zen5 || !is_general {
        return Ok(configured.to_path_buf());
    }

    let sibling = configured.with_file_name(ZEN5);
    if !sibling.is_file() {
        return Err(format!(
            "Zen 5 optimized build not used: {ZEN5} is missing beside {GENERAL}; starting the standard build."
        ));
    }

    match (build_id(configured), build_id(&sibling)) {
        (Some(standard), Some(optimized)) if standard == optimized => Ok(sibling),
        _ => Err(format!(
            "Zen 5 optimized build not used: {ZEN5} does not carry the same build ID as {GENERAL}; starting the standard build."
        )),
    }
}

/// The one build ID embedded by apps/larp/build.rs. The result is cached
/// while file size and modification time remain unchanged: an executable is
/// tens of MiB, and the launcher may prepare several operations per session.
fn build_id(path: &Path) -> Option<String> {
    type Seen = HashMap<PathBuf, (u64, SystemTime, Option<String>)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let stamp = (metadata.len(), modified);

    {
        let cache = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((length, time, id)) = cache.as_ref().and_then(|seen| seen.get(path))
            && (*length, *time) == stamp
        {
            return id.clone();
        }
    }

    let id = scan_build_id(&std::fs::read(path).ok()?);
    let mut cache = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .get_or_insert_with(HashMap::new)
        .insert(path.to_path_buf(), (stamp.0, stamp.1, id.clone()));
    id
}

fn scan_build_id(bytes: &[u8]) -> Option<String> {
    const TAG: &[u8] = b"LARP-BUILD-ID:";
    const ID_LEN: usize = 12 + 1 + 14;
    let mut found: Option<&[u8]> = None;
    let mut rest = bytes;

    while let Some(at) = rest.windows(TAG.len()).position(|window| window == TAG) {
        let tail = &rest[at + TAG.len()..];
        rest = tail;
        let Some(id) = tail
            .get(..ID_LEN)
            .filter(|_| tail.get(ID_LEN) == Some(&b';'))
        else {
            continue;
        };
        let valid = id[..12].iter().all(|byte| byte.is_ascii_hexdigit())
            && id[12] == b'-'
            && id[13..].iter().all(u8::is_ascii_digit);
        if !valid {
            continue;
        }
        match found {
            Some(previous) if previous != id => return None,
            _ => found = Some(id),
        }
    }

    found.map(|id| String::from_utf8_lossy(id).into_owned())
}

/// Zen 5 is AMD family 1Ah or later, and every instruction enabled by
/// target-cpu=znver5 must be available to this process and its OS.
#[cfg(target_arch = "x86_64")]
pub fn runs_zen5() -> bool {
    amd_family().is_some_and(|family| family >= 0x1A) && zen5_features()
}

#[cfg(not(target_arch = "x86_64"))]
pub fn runs_zen5() -> bool {
    false
}

#[cfg(target_arch = "x86_64")]
fn amd_family() -> Option<u32> {
    use std::arch::x86_64::__cpuid;

    // CPUID leaves 0 and 1 are available on every x86-64 processor.
    let vendor = __cpuid(0);
    let name = [vendor.ebx, vendor.edx, vendor.ecx];
    let bytes: Vec<u8> = name.iter().flat_map(|register| register.to_le_bytes()).collect();
    if bytes != b"AuthenticAMD" {
        return None;
    }

    let eax = __cpuid(1).eax;
    let base = (eax >> 8) & 0xF;
    Some(if base == 0xF {
        base + ((eax >> 20) & 0xFF)
    } else {
        base
    })
}

#[cfg(target_arch = "x86_64")]
fn zen5_features() -> bool {
    use std::arch::is_x86_feature_detected as has;

    has!("avx512f")
        && has!("avx512bw")
        && has!("avx512cd")
        && has!("avx512dq")
        && has!("avx512vl")
        && has!("avx512bf16")
        && has!("avx512bitalg")
        && has!("avx512ifma")
        && has!("avx512vbmi")
        && has!("avx512vbmi2")
        && has!("avx512vnni")
        && has!("avx512vp2intersect")
        && has!("avx512vpopcntdq")
        && has!("avxvnni")
        && has!("gfni")
        && has!("vaes")
        && has!("vpclmulqdq")
        && has!("adx")
        && has!("aes")
        && has!("pclmulqdq")
        && has!("rdrand")
        && has!("rdseed")
        && has!("sha")
        && has!("sse4a")
        && has!("xsavec")
        && has!("xsaveopt")
        && has!("xsaves")
}

#[cfg(test)]
mod tests {
    use super::{choose, scan_build_id, GENERAL, ZEN5};

    const CURRENT: &str = "0123456789ab-20261220123456";
    const OLDER: &str = "abcdef012345-20261219120000";

    fn program(id: &str, padding: usize) -> Vec<u8> {
        format!(
            "{}LARP-BUILD-ID:{id};",
            "x".repeat(padding)
        )
        .into_bytes()
    }

    #[test]
    fn reads_only_one_well_formed_build_identity() {
        assert_eq!(
            scan_build_id(&program(CURRENT, 3)).as_deref(),
            Some(CURRENT)
        );
        assert_eq!(scan_build_id(b"no build identity"), None);
        assert_eq!(scan_build_id(b"LARP-BUILD-ID:dev;"), None);

        let mut conflicting = program(CURRENT, 1);
        conflicting.extend(program(OLDER, 2));
        assert_eq!(scan_build_id(&conflicting), None);
    }

    #[test]
    fn selects_only_a_matching_optimized_sibling_on_supported_cpus() {
        let directory = tempfile::tempdir().unwrap();
        let standard = directory.path().join(GENERAL);
        let optimized = directory.path().join(ZEN5);
        std::fs::write(&standard, program(CURRENT, 8)).unwrap();

        // Missing, stale, and development siblings always fall back.
        assert!(choose(&standard, true).unwrap_err().contains("missing"));
        std::fs::write(&optimized, program(OLDER, 9)).unwrap();
        assert_eq!(choose(&standard, true).unwrap(), standard);

        // Only binaries carrying the exact same build identity are paired.
        std::fs::write(&optimized, program(CURRENT, 10)).unwrap();
        assert_eq!(choose(&standard, true).unwrap(), optimized);

        // Unsupported CPUs and custom executable names are never substituted.
        assert_eq!(choose(&standard, false).unwrap(), standard);
        let custom = directory.path().join("larp-test.exe");
        assert_eq!(choose(&custom, true).unwrap(), custom);
    }
}
