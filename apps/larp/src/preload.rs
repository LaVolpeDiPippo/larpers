//! Offline warm-up of shader translations and D3D12 pipeline blobs
//! previously recorded by a normal title run. This command never reads,
//! maps or starts the title executable.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub fn run() -> Result<()> {
    let cfg = larp_core::Config::load()?;
    let shaders = cfg.cache_subdir("shaders")?;
    let env = std::env::var_os("LARP_PIPELINE_CACHE_DIR");
    let pipelines = match larp_core::config::pipelines_override(env.as_deref(), None) {
        Some((dir, _)) => larp_core::config::cache_dir_at(&dir)
            .with_context(|| format!("using pipeline cache {}", dir.display()))?,
        None => cfg.cache_subdir("pipelines")?,
    };

    prepare_shader_replacements();

    println!("mode           offline (the game executable is not loaded or started)");
    println!("shader cache   {}", shaders.display());
    println!("pipeline cache {}", pipelines.display());
    println!("device         creating a D3D12 device for the selected GPU");

    larp_hle::modules::d3d12x::use_shader_cache(shaders, pipelines);
    larp_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    larp_hle::modules::d3d12x::preload_recorded_pipelines().map_err(anyhow::Error::msg)?;

    println!("offline preload completed. You can now launch the game.");
    Ok(())
}

/// Use the same adjacent replacement folders as the packaged runtime, and
/// also the source tree's shaders/replace folder. A source build without
/// replacement files is valid too: in that case use translated shaders.
fn prepare_shader_replacements() {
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
