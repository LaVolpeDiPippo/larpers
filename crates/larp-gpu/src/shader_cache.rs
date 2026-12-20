//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`larp_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. Entries go through
//! `larp-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use larp_pipeline::pack::Found;
use larp_pipeline::{Cache, CacheKey, Converter, Pack};
use larp_shader::emit::{HostShader, NativeSummary, StaticSampler, UserData};
use larp_shader::native::ResourceType;
use larp_shader::resource::RootIndexedView;
use larp_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
/// Compact cache-v06 store; loose files remain readable during background import.
static PACK: OnceLock<Pack> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Learned pixel shaders whose device removal was recorded through DRED.
const LEARNED_FILE: &str = "no-live-quads-learned.txt";
static LEARNED_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Keeps translated shaders in `dir` from now on.
/// Translate a container through the same persistent cache used by the runtime.
/// This warms the translation entry only; it does not create a D3D12 pipeline.
pub fn warm_container(container: &[u8]) -> Result<(), String> {
    host_shader(container).map(drop)
}

/// Whether the persistent shader cache was opened successfully.
pub fn cache_ready() -> bool {
    CACHE.get().is_some()
}

pub fn use_shader_cache(dir: PathBuf) {
    let learned_path = dir.join(LEARNED_FILE);
    let learned: Vec<u64> = std::fs::read_to_string(&learned_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            (line.len() == 16).then(|| u64::from_str_radix(line, 16).ok()).flatten()
        })
        .collect();
    if !learned.is_empty() {
        tracing::info!(
            programs = %learned.iter().map(|h| format!("{h:016x}")).collect::<Vec<_>>().join(","),
            "shader translation: pixel programs from earlier device removals use the safer AMD form ({LEARNED_FILE})"
        );
    }
    larp_shader::emit::set_learned_no_live_quads(learned);
    let _ = LEARNED_PATH.set(learned_path);
    match Cache::open(dir.clone()) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => {
            tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh");
            return;
        }
    }
    if !crate::perf_flags::cache_pack() {
        return;
    }
    match Pack::open(&dir, "shaders") {
        Ok(pack) => {
            tracing::info!(
                entries = pack.len(),
                writable = pack.writable(),
                dead_mb = pack.dead_bytes() >> 20,
                "shader cache: cache-v06 pack opened (read-only while another process writes it; LARP_CACHE_PACK=0 keeps loose files)"
            );
            let writable = pack.writable();
            let import = writable && !pack.imported();
            if PACK.set(pack).is_ok() && writable {
                // Appends do not fsync on title threads. A worker makes them durable.
                let flusher = std::thread::Builder::new()
                    .name("larp-shader-flush".into())
                    .spawn(|| {
                        let Some(pack) = PACK.get() else { return };
                        loop {
                            std::thread::sleep(std::time::Duration::from_millis(500));
                            if pack.flush_due() {
                                flush();
                            }
                        }
                    });
                if let Err(e) = flusher {
                    tracing::warn!(error = %e, "shader cache: flush worker did not start; entries are flushed at shutdown");
                }
            }
            if import {
                let spawned = std::thread::Builder::new()
                    .name("larp-shader-import".into())
                    .spawn(move || {
                        let Some(pack) = PACK.get() else { return };
                        let began = std::time::Instant::now();
                        match pack.import_loose(&dir, loose_key, |bytes| decode(&bytes).is_some().then_some(bytes)) {
                            Ok(r) => tracing::info!(
                                taken = r.taken,
                                mb = r.bytes >> 20,
                                present = r.present,
                                left_out = r.left_out,
                                ms = began.elapsed().as_millis() as u64,
                                "shader cache: loose translations imported into cache-v06"
                            ),
                            Err(e) => tracing::warn!(error = %e, "shader cache: loose translation import failed; entries remain readable on demand"),
                        }
                    });
                if let Err(e) = spawned {
                    tracing::warn!(error = %e, "shader cache: import worker did not start; loose entries are read on demand");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "shader cache: pack unavailable; keeping loose files"),
    }
}

/// A loose cache key, stored as <2 hex digits>/<62 hex digits>.
fn loose_key(prefix: &str, rest: &str) -> Option<larp_pipeline::pack::Key> {
    let hex = [prefix.as_bytes(), rest.as_bytes()].concat();
    if hex.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (byte, pair) in key.iter_mut().zip(hex.chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(key)
}

/// Flushes translated shaders appended since the previous durable index.
pub fn flush() {
    if let Some(pack) = PACK.get()
        && let Err(e) = pack.flush()
    {
        tracing::warn!(error = %e, "shader cache: pending translations were not made durable");
    }
}

/// Records new pixel programs from DRED's stopped command lists. The safer
/// translation is learned only on AMD hosts and only when device removal
/// gave us a real pixel-program hash.
pub(crate) fn learn_from_removal(programs: &[u64]) {
    if programs.is_empty() || !larp_shader::emit::host_is_amd_now() {
        return;
    }
    let Some(path) = LEARNED_PATH.get() else { return };
    let known: std::collections::HashSet<u64> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| u64::from_str_radix(line.trim(), 16).ok())
        .collect();
    let mut new: Vec<u64> = programs.iter().copied().filter(|hash| !known.contains(hash)).collect();
    new.sort_unstable();
    new.dedup();
    if new.is_empty() {
        return;
    }
    let content: String = new.iter().map(|hash| format!("{hash:016x}\n")).collect();
    let result = std::fs::OpenOptions::new().create(true).append(true).open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, content.as_bytes()));
    let names = new.iter().map(|hash| format!("{hash:016x}")).collect::<Vec<_>>().join(",");
    match result {
        Ok(()) => tracing::error!(
            programs = %names,
            "device removal: pixel programs noted for the safer translation on the next start ({LEARNED_FILE})"
        ),
        Err(error) => tracing::warn!(programs = %names, "device removal: pixel programs could not be saved: {error}"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`larp_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`cached`]), of this file (the entries' encoding), of
/// the package version, and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `LARP_` switch a translation reads, `larp_shader::SWITCHES`).
/// Identity of the translator and its effective shader-translation settings.
pub(crate) fn identity() -> [u8; 32] {
    *build()
}

fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = larp_shader::emit::loop_limit();
        if limit != larp_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "LARP_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut hash = blake3::Hasher::new();
        for source in larp_shader::sources().iter().copied().chain([include_str!("shader_cache.rs")]) {
            hash.update(&(source.len() as u64).to_le_bytes());
            hash.update(source.as_bytes());
        }
        hash.update(env!("CARGO_PKG_VERSION").as_bytes());
        hash.update(&limit.to_le_bytes());
        // So are the view heap's null slot (it differs by host GPU) and the
        // null slot that ends the title's slots there (it follows from the
        // host's own regions, `descriptor/host.rs`): a translation cached
        // with another clamp must not be served.
        crate::descriptor::host::probe_view_limit();
        hash.update(&larp_shader::emit::view_heap_limit().to_le_bytes());
        hash.update(&larp_shader::emit::view_title_limit().to_le_bytes());
        // RDNA4 uses a different, adapter-gated f32-to-f16 shader lowering.
        hash.update(&[u8::from(crate::perf_flags::is_rdna4())]);
        hash.update(&larp_shader::emit::rdna4_float().to_le_bytes());
        // And whether the host runs waves of 32 (wave64 programs are made
        // for them then), whether AMD BVH atomic fences are active, and the
        // switches whose default differs under Wine (`LARP_LOOP_EXIT`,
        // `LARP_JOIN_EDGES`): their names in `SWITCHES` below see only what
        // the environment says.
        hash.update(&[
            u8::from(larp_shader::emit::host_uses_wave32()),
            u8::from(larp_shader::emit::bvh_fences_enabled()),
            u8::from(larp_shader::emit::heap_first_lane_enabled()),
            u8::from(larp_shader::emit::loop_exit()),
            u8::from(larp_shader::emit::join_edges()),
        ]);
        // So are the switches a translation reads: without them here a
        // run with a translator switch set is served the translations an
        // earlier run of the same executable cached with the switch unset.
        for name in larp_shader::SWITCHES {
            hash.update(name.as_bytes());
            hash.update(b"=");
            if let Some(value) = std::env::var_os(name) {
                hash.update(value.as_encoded_bytes());
            }
            hash.update(&[0]);
        }
        // And `LARP_NO_LIVE_QUADS` as it comes out on this host, an AMD card's default
        // included (the host device is made by now, as for the fences above): nothing when
        // it takes no program, so the keys of other hosts stay as they were.
        if let Some(value) = larp_shader::emit::no_live_quads_key() {
            hash.update(b"LARP_NO_LIVE_QUADS=");
            hash.update(value.as_bytes());
            hash.update(&[0]);
        }
        // And which clean-up passes ran over the translated code.
        hash.update(&larp_shader::emit::shader_opt().to_le_bytes());
        *hash.finalize().as_bytes()
    })
}

/// The translated host shader, from the cache when there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    host_shader_with_summary(container).map(|(shader, _)| shader)
}

/// The translated shader plus native metadata needed by pipeline creation.
pub(crate) fn host_shader_with_summary(
    container: &[u8],
) -> Result<(HostShader, NativeSummary), String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_with_summary(c).map_err(|e| e.to_string());
    translation(container, "shader.dxil", translate)
}

/// The quad-mask variant, without the native metadata.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    host_shader_quad_masked_with_summary(container).map(|(shader, _)| shader)
}

/// The quad-mask variant plus its native metadata.
pub(crate) fn host_shader_quad_masked_with_summary(
    container: &[u8],
) -> Result<(HostShader, NativeSummary), String> {
    let translate = |c: &[u8]| {
        larp_shader::emit::translate_quad_masked_with_summary(c).map_err(|e| e.to_string())
    };
    translation(container, "shader-quad-mask.dxil", translate)
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<(HostShader, NativeSummary), String> + Send + Sync,
) -> Result<(HostShader, NativeSummary), String> {
    match CACHE.get() {
        Some(cache) => cached(
            cache,
            id,
            build(),
            larp_shader::emit::host_uses_wave32(),
            larp_shader::emit::differs_by_diagnostics(container),
            &larp_shader::emit::rules_for(container),
            container,
            translate,
        ),
        None => translate(container),
    }
}

/// The cache entry's converter: the build, host wave mode, diagnostics mark,
/// rules and container in ([`KEYED`] bytes before the container), the encoded
/// translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    /// The converter's name: the translation or its quad mask variant.
    id: &'static str,
    translate: F,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<(HostShader, NativeSummary), String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn version(&self) -> u32 {
        // Version 3 adds native-program metadata to the translated shader entry.
        3
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let (shader, summary) = (self.translate)(input).map_err(anyhow::Error::msg)?;
        let _zone = larp_tracy::zone!("shader cache: encode");
        Ok(encode(&shader, &summary))
    }
}

/// The key's bytes before the container: the build, the host wave mode, the
/// diagnostics mark and the rules.
const KEYED: usize = 32 + 1 + 1 + 32 + 1;

/// Builds the small portion of the shader-cache key that precedes the container.
/// Keeping it separate lets the content-addressed cache hash both slices
/// without allocating a second buffer proportional to the container size.
fn cache_key_prefix(
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    learned: bool,
) -> [u8; KEYED] {
    let mut prefix = [0u8; KEYED];
    prefix[..32].copy_from_slice(build);
    prefix[32] = u8::from(wave32);
    prefix[33] = u8::from(diagnostics);
    prefix[34..66].copy_from_slice(rules);
    prefix[66] = u8::from(learned);
    prefix
}

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`larp_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`larp_shader::emit::rules_for`).
fn cached(
    cache: &Cache,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<(HostShader, NativeSummary), String> + Send + Sync,
) -> Result<(HostShader, NativeSummary), String> {
    // Only the learned shaders get a different cache key; learning one
    // crash must not invalidate translations for every other program.
    let learned = larp_shader::emit::learned_takes(container);
    let prefix = cache_key_prefix(build, wave32, diagnostics, rules, learned);
    let converter = Translate {
        id,
        translate,
        ran: AtomicBool::new(false),
    };
    if let Some(pack) = PACK.get() {
        return cached_in_pack(pack, cache, &converter, &prefix, container);
    }
    for _ in 0..2 {
        let path = cache
            .get_or_convert_with_prefix(&converter, &prefix, container)
            .map_err(|e| format!("{e:#}"))?;
        let read = {
            let _zone = larp_tracy::zone!("shader cache: read");
            std::fs::read(&path).ok().and_then(|b| decode(&b))
        };
        if let Some(shader) = read {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: {what}");
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "shader cache: entry unreadable, translated again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

/// Compact cache-v06 lookup. On a miss, an earlier loose entry is still
/// accepted until the asynchronous import has marked the pack complete.
fn cached_in_pack<F: Fn(&[u8]) -> Result<(HostShader, NativeSummary), String> + Send + Sync>(
    pack: &Pack,
    loose: &Cache,
    converter: &Translate<F>,
    prefix: &[u8],
    container: &[u8],
) -> Result<(HostShader, NativeSummary), String> {
    let key = CacheKey::with_prefix(converter, prefix, container);
    let raw = *key.as_bytes();
    match {
        let _zone = larp_tracy::zone!("shader cache: pack read");
        pack.get(&raw)
    } {
        Found::Entry(bytes) => {
            if let Some(shader) = decode(&bytes) {
                HITS.fetch_add(1, Ordering::Relaxed);
                return Ok(shader);
            }
            tracing::debug!("shader cache: invalid packed translation; rebuilding it");
            let _ = pack.remove(&raw);
        }
        Found::Damaged => {
            tracing::debug!("shader cache: damaged packed translation; rebuilding it");
            let _ = pack.remove(&raw);
        }
        Found::Absent => {}
    }
    // A previous build kept one file per shader. Read it until the import
    // worker completes, then pack it on demand so the first run stays warm.
    if !pack.imported()
        && let Some((bytes, shader)) = std::fs::read(loose.path_for(&key))
            .ok()
            .and_then(|bytes| decode(&bytes).map(|shader| (bytes, shader)))
    {
        let _ = pack.put(&raw, &bytes);
        HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(shader);
    }
    let (shader, summary) = (converter.translate)(container)?;
    let bytes = {
        let _zone = larp_tracy::zone!("shader cache: encode");
        encode(&shader, &summary)
    };
    if let Err(e) = pack.put(&raw, &bytes) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(error = %e, "shader cache: a translation was not kept in the pack (warning shown once)");
        }
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    Ok((shader, summary))
}

const MAGIC: &[u8; 4] = b"VSH2";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

fn resource_code(kind: ResourceType) -> u32 {
    match kind {
        ResourceType::Srv => 0,
        ResourceType::Sampler => 1,
        ResourceType::Cbv => 2,
        ResourceType::Uav => 3,
        ResourceType::Other(value) => 4 + u32::from(value),
    }
}

fn resource_kind(code: u32) -> Option<ResourceType> {
    Some(match code {
        0 => ResourceType::Srv,
        1 => ResourceType::Sampler,
        2 => ResourceType::Cbv,
        3 => ResourceType::Uav,
        value => ResourceType::Other(u8::try_from(value.checked_sub(4)?).ok()?),
    })
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader, summary: &NativeSummary) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }

    let flags = u32::from(summary.stores)
        | (u32::from(summary.stores_by_address) << 1)
        | (u32::from(summary.stores_images) << 2)
        | (u32::from(summary.builder) << 3)
        | (u32::from(summary.threads.is_some()) << 4);
    word(&mut out, flags);
    if let Some([x, y, z]) = summary.threads {
        for value in [x, y, z] {
            word(&mut out, value);
        }
    }
    word(&mut out, summary.used.len() as u32);
    for used in &summary.used {
        for value in [
            resource_code(used.kind),
            root_code(used.root),
            used.table_offset_dwords,
            used.lower_bound,
            used.stride,
            u32::from(used.dwords),
            u32::from(used.user_data),
            u32::from(used.slot),
        ] {
            word(&mut out, value);
        }
    }
    out
}

fn decode(bytes: &[u8]) -> Option<(HostShader, NativeSummary)> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }

    let flags = r.word()?;
    let threads = if flags & (1 << 4) != 0 {
        Some([r.word()?, r.word()?, r.word()?])
    } else {
        None
    };
    let n = r.word()? as usize;
    if n > 65_536 {
        return None;
    }
    let mut used = Vec::with_capacity(n);
    for _ in 0..n {
        used.push(larp_shader::native::UsedResource {
            kind: resource_kind(r.word()?)?,
            root: root_type(r.word()?),
            table_offset_dwords: r.word()?,
            lower_bound: r.word()?,
            stride: r.word()?,
            dwords: u8::try_from(r.word()?).ok()?,
            user_data: u8::try_from(r.word()?).ok()?,
            slot: u8::try_from(r.word()?).ok()?,
        });
    }
    let summary = NativeSummary {
        used,
        stores: flags & 1 != 0,
        stores_by_address: flags & 2 != 0,
        stores_images: flags & 4 != 0,
        builder: flags & 8 != 0,
        threads,
    };
    r.0.is_empty().then_some((
        HostShader {
            stage,
            dxil,
            user_data,
            samplers,
            static_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            root_indexed_views,
            half_views,
            half_accesses,
            lds_meetings,
            constant_reads,
            slot_views,
        },
        summary,
    ))
}

#[cfg(test)]
#[path = "../../larp-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

#[cfg(test)]
#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use larp_shader::emit::{self, host::Host};

    let host = Host::new().expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache,
                  container: &[u8],
                  translate: fn(&[u8]) -> Result<(HostShader, NativeSummary), String>| {
        let build = build();
        cached(
            cache,
            "shader.dxil",
            build,
            emit::host_uses_wave32(),
            emit::differs_by_diagnostics(container),
            &emit::rules_for(container),
            container,
            translate,
        )
        .map(|(shader, _)| shader)
        .expect("load shader translation")
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| {
            emit::translate_with_summary(bytes).map_err(|e| e.to_string())
        })
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}
#[cfg(test)]
mod cache_key_tests {
    use super::*;

    #[test]
    fn native_summary_round_trips_with_shader_payload_and_rejects_bad_tails() {
        let shader = HostShader {
            stage: HwStage::Cs,
            dxil: vec![1, 2, 3, 4],
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0; 2],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        };
        let summary = NativeSummary {
            used: vec![larp_shader::native::UsedResource {
                kind: ResourceType::Other(17),
                root: RootType::Other(9),
                table_offset_dwords: 12,
                lower_bound: 3,
                stride: 24,
                dwords: 8,
                user_data: 4,
                slot: 2,
            }],
            stores: true,
            stores_by_address: false,
            stores_images: true,
            threads: Some([8, 4, 1]),
            builder: true,
        };
        let encoded = encode(&shader, &summary);
        assert_eq!(decode(&encoded), Some((shader, summary)));
        let mut truncated = encoded.clone();
        truncated.pop();
        assert!(decode(&truncated).is_none());
        let mut trailing = encoded;
        trailing.push(0);
        assert!(decode(&trailing).is_none());
    }

    #[test]
    fn prefix_preserves_the_legacy_shader_cache_key_bytes() {
        let build = [0x5au8; 32];
        let rules = [0xa5u8; 32];
        let wave = [1u8];
        let diagnostics = [0u8];
        let learned = [1u8];
        let expected = [
            &build[..],
            &wave[..],
            &diagnostics[..],
            &rules[..],
            &learned[..],
        ]
        .concat();

        let prefix = cache_key_prefix(&build, true, false, &rules, true);
        assert_eq!(prefix.as_slice(), expected.as_slice());
        assert_eq!(prefix.len(), KEYED);
    }
}

