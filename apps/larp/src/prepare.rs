//! Offline discovery and warming of the persistent shader-translation cache.
//! D3D12 pipeline creation remains the job of the separate preload command.

mod discovery;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;

use anyhow::{Context, Result};
use larp_shader::{Container, FourCC};
use walkdir::WalkDir;

const DEFAULT_WORKERS: usize = 2;
const MAX_WORKERS: usize = 4;
const QUEUE_BYTES: usize = 128 << 20;

struct ByteBudget {
    used: Mutex<usize>,
    ready: Condvar,
    limit: usize,
}

impl ByteBudget {
    fn new(limit: usize) -> Self {
        Self {
            used: Mutex::new(0),
            ready: Condvar::new(),
            limit,
        }
    }

    fn acquire(self: &Arc<Self>, bytes: usize) -> Option<Permit> {
        if bytes > self.limit {
            return None;
        }
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while used.saturating_add(bytes) > self.limit {
            used = self.ready.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += bytes;
        Some(Permit {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

struct Permit {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(self.bytes);
        self.budget.ready.notify_all();
    }
}

struct Job {
    container: Vec<u8>,
    _permit: Permit,
}

#[derive(Default)]
struct Totals {
    files: AtomicU64,
    oversized_files: AtomicU64,
    candidates: AtomicU64,
    queued: AtomicU64,
    warmed: AtomicU64,
    duplicates: AtomicU64,
    without_dxil: AtomicU64,
    invalid: AtomicU64,
    too_large: AtomicU64,
    failures: AtomicU64,
    scan_errors: AtomicU64,
    examples: Mutex<Vec<String>>,
}

impl Totals {
    fn example(&self, message: String) {
        let mut examples = self.examples.lock().unwrap_or_else(|e| e.into_inner());
        if examples.len() < 5 {
            examples.push(message);
        }
    }
}

pub fn run(paths: Vec<PathBuf>, requested_workers: Option<usize>) -> Result<()> {
    crate::preload::prepare_shader_replacements();
    let paths = crate::default_paths(paths)?;
    let available = thread::available_parallelism().map_or(DEFAULT_WORKERS, |n| n.get());
    let workers = requested_workers
        .map(|n| n.clamp(1, MAX_WORKERS))
        .unwrap_or_else(|| available.min(DEFAULT_WORKERS).max(1));

    // Match the diagnostic offline translator's target selection.
    // On RDNA4, set LARP_RDNA4=1 so prewarmed entries match runtime output.
    let rdna4 = std::env::var("LARP_RDNA4").is_ok_and(|v| v.trim() == "1");
    larp_shader::emit::pin_host_rdna4(rdna4);
    if let Some(wave) = std::env::var("LARP_HOST_MAX_WAVE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
    {
        larp_shader::emit::set_host_max_wave(wave);
    }

    let cfg = larp_core::Config::load()?;
    let shaders = cfg.cache_subdir("shaders")?;
    let pipeline_env = std::env::var_os("LARP_PIPELINE_CACHE_DIR");
    let pipelines = match larp_core::config::pipelines_override(pipeline_env.as_deref(), None) {
        Some((dir, _)) => larp_core::config::cache_dir_at(&dir)
            .with_context(|| format!("using pipeline cache {}", dir.display()))?,
        None => cfg.cache_subdir("pipelines")?,
    };
    larp_hle::modules::d3d12x::use_shader_cache(shaders.clone(), pipelines);
    larp_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        larp_hle::modules::d3d12x::shader_cache_ready(),
        "the persistent shader cache could not be opened; see the LARP log for its path and error"
    );

    println!("shader preparation: scanning files; no game executable or D3D12 device is started");
    println!("shader cache: {}", shaders.display());
    println!(
        "target: {}; set LARP_RDNA4=1 for the RX 9000 / RDNA4 translation variant",
        if rdna4 { "RDNA4" } else { "generic" }
    );
    println!(
        "workers: {workers}; source-container memory budget: {} MiB",
        QUEUE_BYTES >> 20
    );

    let totals = Arc::new(Totals::default());
    let budget = Arc::new(ByteBudget::new(QUEUE_BYTES));
    let seen = Arc::new(Mutex::new(HashSet::<[u8; 32]>::new()));
    let (sender, receiver) = mpsc::sync_channel::<Job>(workers.saturating_mul(2).max(1));
    let receiver = Arc::new(Mutex::new(receiver));

    thread::scope(|scope| {
        for _ in 0..workers {
            let receiver = Arc::clone(&receiver);
            let totals = Arc::clone(&totals);
            scope.spawn(move || {
                loop {
                    let next = {
                        let guard = receiver.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    let Ok(job) = next else { break };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        larp_hle::modules::d3d12x::warm_shader_container(&job.container)
                    }));
                    match result {
                        Ok(Ok(())) => {
                            totals.warmed.fetch_add(1, Relaxed);
                        }
                        Ok(Err(error)) => {
                            totals.failures.fetch_add(1, Relaxed);
                            totals.example(format!(
                                "translation failed: {}",
                                error.chars().take(240).collect::<String>()
                            ));
                        }
                        Err(_) => {
                            totals.failures.fetch_add(1, Relaxed);
                            totals.example("translation worker recovered from a shader panic".into());
                        }
                    }
                    drop(job);
                }
            });
        }

        for root in &paths {
            for entry in WalkDir::new(root).into_iter() {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        totals.scan_errors.fetch_add(1, Relaxed);
                        totals.example(format!("directory scan: {error}"));
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        totals.scan_errors.fetch_add(1, Relaxed);
                        totals.example(format!("{}: {error}", path.display()));
                        continue;
                    }
                };
                if metadata.len() > crate::shader::MAX_FILE {
                    totals.oversized_files.fetch_add(1, Relaxed);
                    continue;
                }
                totals.files.fetch_add(1, Relaxed);

                let result = discovery::visit(path, |candidate| {
                    totals.candidates.fetch_add(1, Relaxed);
                    if candidate.len() > discovery::MAX_SHADER_BYTES {
                        totals.too_large.fetch_add(1, Relaxed);
                        return true;
                    }
                    let has_dxil = match Container::parse(candidate.as_ref()) {
                        Ok(container) => container.part(FourCC::DXIL).is_some(),
                        Err(_) => {
                            totals.invalid.fetch_add(1, Relaxed);
                            return true;
                        }
                    };
                    if !has_dxil {
                        totals.without_dxil.fetch_add(1, Relaxed);
                        return true;
                    }

                    let digest = *blake3::hash(candidate.as_ref()).as_bytes();
                    if !seen.lock().unwrap_or_else(|e| e.into_inner()).insert(digest) {
                        totals.duplicates.fetch_add(1, Relaxed);
                        return true;
                    }

                    let Some(permit) = budget.acquire(candidate.len()) else {
                        totals.too_large.fetch_add(1, Relaxed);
                        return true;
                    };
                    let job = Job {
                        container: candidate.into_owned(),
                        _permit: permit,
                    };
                    if sender.send(job).is_err() {
                        return false;
                    }
                    totals.queued.fetch_add(1, Relaxed);
                    true
                });
                if let Err(error) = result {
                    totals.scan_errors.fetch_add(1, Relaxed);
                    totals.example(format!("{}: {error}", path.display()));
                }
            }
        }
        drop(sender);
    });

    // The pack writer is asynchronous; make this process's finished batch durable.
    larp_hle::modules::d3d12x::flush_shader_cache();

    println!(
        "files: {}; oversized files skipped: {}",
        totals.files.load(Relaxed),
        totals.oversized_files.load(Relaxed)
    );
    println!(
        "containers: {}; queued: {}; warmed: {}; duplicates: {}",
        totals.candidates.load(Relaxed),
        totals.queued.load(Relaxed),
        totals.warmed.load(Relaxed),
        totals.duplicates.load(Relaxed)
    );
    println!(
        "skipped: no DXIL {}; invalid {}; oversized {}; translation failures {}; scan errors {}",
        totals.without_dxil.load(Relaxed),
        totals.invalid.load(Relaxed),
        totals.too_large.load(Relaxed),
        totals.failures.load(Relaxed),
        totals.scan_errors.load(Relaxed)
    );
    let examples = totals.examples.lock().unwrap_or_else(|e| e.into_inner());
    for example in examples.iter() {
        println!("  {example}");
    }
    println!("translation cache flushed; recorded D3D12 pipelines were not compiled.");
    println!("Run larp preload separately to warm pipelines already recorded by the runtime.");
    Ok(())
}
