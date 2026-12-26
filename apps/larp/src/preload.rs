//! Offline warm-up of shader translations and D3D12 pipeline blobs
//! previously recorded by a normal title run. This command never reads,
//! maps or starts the title executable.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

const BATCH_CHILD: &str = "LARP_PRELOAD_BATCH_CHILD";
const PROGRESS_FILE: &str = "LARP_PRELOAD_PROGRESS_FILE";
const MAX_BATCHES: usize = 128;

#[derive(Default, Debug)]
struct BatchProgress {
    phase: String,
    processed: u64,
    total: u64,
    created: u64,
    loaded: u64,
    cached: u64,
    deferred_ram: u64,
    deferred_gpu: u64,
    manifest_cached: u64,
    library_cached: u64,
    skipped_policy: u64,
    failed: u64,
    missing_shaders: u64,
}

impl BatchProgress {
    fn deferred(&self) -> u64 {
        self.deferred_ram.saturating_add(self.deferred_gpu)
    }

    /// Work newly completed during this pass. Manifest hits are already
    /// persistent from earlier passes and must not count as new progress.
    fn newly_completed(&self) -> u64 {
        self.created
            .saturating_add(self.loaded)
            .saturating_add(self.library_cached)
            .saturating_add(self.cached)
    }
}

fn parse_progress(contents: &str) -> Option<BatchProgress> {
    let mut progress = BatchProgress::default();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "phase" => progress.phase = value.trim().to_owned(),
            "processed" => progress.processed = value.trim().parse().ok()?,
            "total" => progress.total = value.trim().parse().ok()?,
            "created" => progress.created = value.trim().parse().ok()?,
            "loaded" => progress.loaded = value.trim().parse().ok()?,
            "cached" => progress.cached = value.trim().parse().ok()?,
            "deferred_ram" => progress.deferred_ram = value.trim().parse().ok()?,
            "deferred_gpu" => progress.deferred_gpu = value.trim().parse().ok()?,
            "manifest_cached" => progress.manifest_cached = value.trim().parse().ok()?,
            "library_cached" => progress.library_cached = value.trim().parse().ok()?,
            "skipped_policy" => progress.skipped_policy = value.trim().parse().ok()?,
            "failed" => progress.failed = value.trim().parse().ok()?,
            "missing_shaders" => progress.missing_shaders = value.trim().parse().ok()?,
            _ => {}
        }
    }
    (!progress.phase.is_empty()).then_some(progress)
}

pub fn run() -> Result<()> {
    let cfg = larp_core::Config::load()?;
    let shaders = cfg.cache_subdir("shaders")?;
    let env = std::env::var_os("LARP_PIPELINE_CACHE_DIR");
    let pipelines = match larp_core::config::pipelines_override(env.as_deref(), None) {
        Some((dir, _)) => larp_core::config::cache_dir_at(&dir)
            .with_context(|| format!("using pipeline cache {}", dir.display()))?,
        None => cfg.cache_subdir("pipelines")?,
    };

    // A child owns one D3D12 device and one bounded batch. Its process exit
    // releases translator state and driver allocations before the next batch.
    if std::env::var(BATCH_CHILD).as_deref() == Ok("1") {
        return run_single_batch(shaders, pipelines);
    }

    run_batches(&pipelines)
}

fn run_batches(pipelines: &Path) -> Result<()> {
    let progress_path = std::env::var_os(PROGRESS_FILE)
        .map(PathBuf::from)
        .unwrap_or_else(|| pipelines.join("offline-preload-progress.txt"));
    let exe = std::env::current_exe().context("locating the LARP executable for batch preload")?;
    // Preserve global CLI arguments such as --lang when relaunching ourselves.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        bail!("Could not reconstruct the preload command line for the batch worker.");
    }

    let mut batches = 0usize;
    let mut total_created = 0u64;
    let mut total_loaded = 0u64;
    let mut total_cached = 0u64;
    let mut total_library_cached = 0u64;
    let mut total_manifest_hits = 0u64;
    let mut final_progress = BatchProgress::default();

    loop {
        if batches >= MAX_BATCHES {
            bail!(
                "Offline preload reached its safety limit of {MAX_BATCHES} process batches.                  The cache already contains the completed batches; rerun preload to continue."
            );
        }
        batches += 1;

        if progress_path.exists() {
            std::fs::remove_file(&progress_path)
                .with_context(|| format!("removing stale preload progress file {}", progress_path.display()))?;
        }

        println!(
            "batch {batches}: starting a fresh offline compiler process; completed batches remain cached"
        );
        let status = Command::new(&exe)
            .args(&args)
            .env(BATCH_CHILD, "1")
            .env(PROGRESS_FILE, &progress_path)
            .status()
            .context("starting the offline pipeline-preload worker process")?;

        let raw = std::fs::read_to_string(&progress_path)
            .with_context(|| format!("reading preload progress from {}", progress_path.display()))?;
        let progress = parse_progress(&raw)
            .context("the preload worker did not write a valid progress record")?;

        println!(
            "batch {batches}: phase={}, processed={}/{}, new={}, already in manifest={}, deferred={}, policy skips={}, failures={}",
            progress.phase,
            progress.processed,
            progress.total,
            progress.newly_completed(),
            progress.manifest_cached,
            progress.deferred(),
            progress.skipped_policy,
            progress.failed,
        );

        if !status.success() {
            bail!(
                "Offline preload batch {batches} failed with status {status}.                  See the LARP log and the last progress record at {}.",
                progress_path.display()
            );
        }
        if progress.phase != "completed" && progress.phase != "completed_partial" {
            bail!(
                "Offline preload batch {batches} ended in unexpected phase '{}'.",
                progress.phase
            );
        }

        total_created = total_created.saturating_add(progress.created);
        total_loaded = total_loaded.saturating_add(progress.loaded);
        total_cached = total_cached.saturating_add(progress.cached);
        total_library_cached = total_library_cached.saturating_add(progress.library_cached);
        total_manifest_hits = total_manifest_hits.saturating_add(progress.manifest_cached);
        final_progress = progress;

        if final_progress.deferred() == 0 {
            break;
        }

        let newly_completed = final_progress.newly_completed();
        if newly_completed == 0 {
            bail!(
                "Offline preload made no new progress in batch {batches}: {} pipelines remain deferred                  (RAM: {}, GPU memory: {}). The persistent cache is intact; close memory-heavy apps                  and rerun preload when more RAM is available.",
                final_progress.deferred(),
                final_progress.deferred_ram,
                final_progress.deferred_gpu,
            );
        }
    }

    println!(
        "offline preload finished after {batches} batch(es): created={total_created},          loaded_from_blobs={total_loaded}, reused_compute_library={total_library_cached},          reused_existing_blobs={total_cached}, reused_manifest_entries={total_manifest_hits}"
    );
    if final_progress.skipped_policy > 0 || final_progress.failed > 0 {
        println!(
            "warning: {} pipeline(s) were excluded by safety policy and {} had translation/creation failures;              these were not silently counted as successfully compiled",
            final_progress.skipped_policy,
            final_progress.failed
        );
    }
    println!("offline preload completed. You can now launch the game.");
    Ok(())
}

fn run_single_batch(shaders: PathBuf, pipelines: PathBuf) -> Result<()> {
    prepare_shader_replacements();

    println!("mode           offline (one bounded batch; game executable is not loaded or started)");
    println!("shader cache   {}", shaders.display());
    println!("pipeline cache {}", pipelines.display());
    println!("device         creating a D3D12 device for the selected GPU");

    larp_hle::modules::d3d12x::use_shader_cache(shaders, pipelines);
    larp_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    larp_hle::modules::d3d12x::preload_recorded_pipelines().map_err(anyhow::Error::msg)?;

    println!("offline preload batch completed.");
    Ok(())
}

/// Use the same adjacent replacement folders as the packaged runtime, and
/// also the source tree's shaders/replace folder. A source build without
/// replacement files is valid too: in that case use translated shaders.
pub(crate) fn prepare_shader_replacements() {
    if std::env::var_os("LARP_SHADER_REPLACE").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        // Let shader_replace::open produce its own diagnostic.
        return;
    };
    let binary = exe.parent().unwrap_or(Path::new("."));
    let mut candidates = vec![
        binary.join("shader-replace"),
        binary.join("shaders").join("replace"),
    ];
    // Cargo's build.rs output is target/shader-replace when the executable
    // is target/<profile>/larp.exe. Prefer it over the source-only HLSL tree.
    if let Some(target) = binary.parent() {
        candidates.push(target.join("shader-replace"));
    }
    if let Some(root) = binary.parent().and_then(Path::parent) {
        candidates.push(root.join("shader-replace"));
        candidates.push(root.join("shaders").join("replace"));
    }
    if let Some(found) = candidates.into_iter().find(|dir| dir.is_dir()) {
        // Rust 2024 marks environment mutation unsafe; this happens before
        // the D3D12 device and its worker threads are created.
        unsafe { std::env::set_var("LARP_SHADER_REPLACE", found) };
    } else {
        unsafe { std::env::set_var("LARP_SHADER_REPLACE", "0") };
    }
}

#[cfg(test)]
mod tests {
    use super::{BatchProgress, parse_progress};

    #[test]
    fn progress_parser_reads_batch_counters() {
        let progress = parse_progress(
            "phase=completed_partial\nprocessed=100\ntotal=100\ncreated=10\nloaded=20\ncached=5\ndeferred_ram=60\ndeferred_gpu=2\nmanifest_cached=3\nskipped_policy=1\nfailed=0\nmissing_shaders=0\n",
        )
        .unwrap();
        assert_eq!(progress.processed, 100);
        assert_eq!(progress.total, 100);
        assert_eq!(progress.newly_completed(), 35);
        assert_eq!(progress.deferred(), 62);
        assert_eq!(progress.manifest_cached, 3);
    }

    #[test]
    fn manifest_hits_do_not_count_as_new_progress() {
        let progress = BatchProgress {
            manifest_cached: 80_000,
            deferred_ram: 3_000,
            ..Default::default()
        };
        assert_eq!(progress.newly_completed(), 0);
        assert_eq!(progress.deferred(), 3_000);
    }

    #[test]
    fn progress_parser_rejects_missing_or_malformed_counters() {
        assert!(parse_progress("created=10\n").is_none());
        assert!(parse_progress("phase=compiling\ncreated=nope\n").is_none());
    }
}
