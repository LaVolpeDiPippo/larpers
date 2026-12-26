use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use crate::config::{LauncherConfig, GAME_EXE};

#[derive(Clone, Debug)]
pub struct LaunchPlan {
    pub executable: PathBuf,
    pub arguments: Vec<OsString>,
    pub working_directory: PathBuf,
    pub environment: BTreeMap<OsString, OsString>,
    pub remove_environment: Vec<OsString>,
    pub log_directory: PathBuf,
}

impl LaunchPlan {
    pub fn command_line(&self) -> String {
        let mut text = format!("\"{}\"", self.executable.display());
        for argument in &self.arguments {
            text.push(' ');
            text.push_str(&quote(argument));
        }
        text
    }
}

fn quote(value: &OsStr) -> String {
    let value = value.to_string_lossy();
    if value.chars().any(char::is_whitespace) {
        format!("\"{}\"", value.replace('"', "\\\""))
    } else {
        value.into_owned()
    }
}

fn set_path(environment: &mut BTreeMap<OsString, OsString>, key: &str, value: &Path) {
    environment.insert(OsString::from(key), value.as_os_str().to_os_string());
}

/// Builds the child process plan without starting the game or changing any files.
/// Resolution is intentionally not an environment variable: it lives in the same
/// settings.ini that F10 edits, so a saved F10 value is not pinned by the launcher.
pub fn build_launch_plan(config: &LauncherConfig, root: &Path) -> Result<LaunchPlan> {
    ensure!(
        config.larp_executable.is_file(),
        "larp.exe non trovato: seleziona l'eseguibile LARP."
    );
    ensure!(
        config.game_directory.join(GAME_EXE).is_file(),
        "La cartella scelta non contiene {GAME_EXE}."
    );
    ensure!(!config.cache_directory.as_os_str().is_empty(), "Imposta la cartella cache.");
    ensure!(!config.data_directory.as_os_str().is_empty(), "Imposta la cartella dati/salvataggi.");
    ensure!(!config.pipeline_directory.as_os_str().is_empty(), "Imposta la cartella pipeline.");
    ensure!(!config.mods_directory.as_os_str().is_empty(), "Imposta la cartella mod.");

    let executable = config.larp_executable.clone();
    let game_executable = config.game_directory.join(GAME_EXE);
    let arguments = vec![
        OsString::from("run"),
        game_executable.into_os_string(),
        OsString::from("--console"),
        OsString::from(config.console.argument()),
        OsString::from("--execute"),
    ];

    let mut environment = BTreeMap::new();
    let mut remove_environment: Vec<OsString> = [
        "LARP_NATIVE_OUTPUT",
        "LARP_NATIVE_SIZE",
        "LARP_RESOLUTION",
        "LARP_PRELOAD",
        "LARP_PRELOAD_CPU",
        "LARP_COMPILER_GUARD",
        "LARP_PRELOAD_PROGRESS_FILE",
        "LARP_LOG_FILE",
        "LARP_FRAME_GENERATION",
        "LARP_FRAME_GENERATOR",
        "LARP_FSR_FG_PROXY",
        "LARP_SDL_PATH",
        "LARP_MODS_DIR",
        "LARP_PRELOAD_THREADS",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();

    set_path(&mut environment, "LARP_ROOT", root);
    set_path(&mut environment, "LARP_GAME_DIR", &config.game_directory);
    set_path(&mut environment, "LARP_CACHE_DIR", &config.cache_directory);
    set_path(&mut environment, "LARP_DATA_DIR", &config.data_directory);
    set_path(&mut environment, "LARP_PIPELINE_CACHE_DIR", &config.pipeline_directory);
    environment.insert(
        OsString::from("LARP_DSTORAGE_ORDERING"),
        OsString::from(config.direct_storage_ordering.argument()),
    );

    // The configured folder is searched before the legacy mods folders. The runtime
    // recursively scans it, preserving a separate subdirectory for every installed package.
    set_path(&mut environment, "LARP_MODS_DIR", &config.mods_directory);

    // SDL3 is an optional user-mode controller runtime, not a kernel driver. The
    // game already has native XInput and PlayStation HID support without this file.
    if config.sdl_directory.join("SDL3.dll").is_file() {
        set_path(&mut environment, "LARP_SDL_PATH", &config.sdl_directory);
    } else {
        remove_environment.push(OsString::from("LARP_SDL_PATH"));
    }

    // AMD's FidelityFX FSR frame-generation swap-chain wrapper remains opt-in:
    // it is experimental and only applies when the AMD FSR FG runtime is available.
    if config.amd_fsr_swapchain {
        environment.insert(OsString::from("LARP_FSR_FG_PROXY"), OsString::from("1"));
    } else {
        remove_environment.push(OsString::from("LARP_FSR_FG_PROXY"));
    }

    match config.input_mode {
        crate::config::InputMode::Automatic => {
            remove_environment.push(OsString::from("LARP_CONTROLS"));
            remove_environment.push(OsString::from("LARP_PROMPTS"));
        }
        crate::config::InputMode::KeyboardMouse => {
            environment.insert(OsString::from("LARP_CONTROLS"), OsString::from("mnk"));
            environment.insert(OsString::from("LARP_PROMPTS"), OsString::from("keys"));
        }
        crate::config::InputMode::Gamepad => {
            environment.insert(OsString::from("LARP_CONTROLS"), OsString::from("pad"));
            environment.insert(OsString::from("LARP_PROMPTS"), OsString::from("auto"));
        }
    }

    if config.mods_enabled {
        remove_environment.push(OsString::from("LARP_NO_MODS"));
    } else {
        environment.insert(OsString::from("LARP_NO_MODS"), OsString::from("1"));
    }

    // The existing normal launcher enables DRED even without the GPU profiling BAT.
    // The profiling option adds the expensive per-draw/dispatch timestamps and keeps
    // the session watch explicitly enabled for a short diagnostic run.
    environment.insert(OsString::from("LARP_D3D12_DRED"), OsString::from("1"));
    if config.gpu_profiling {
        environment.insert(OsString::from("LARP_CARD_TIMES"), OsString::from("1"));
        environment.insert(OsString::from("LARP_SESSION_WATCH"), OsString::from("1"));
    } else {
        remove_environment.push(OsString::from("LARP_CARD_TIMES"));
    }

    let binary_directory = executable.parent().unwrap_or(root);
    // Cargo's build.rs writes compiled replacements to target/shader-replace,
    // one directory above target/<profile>. Packaged builds keep them beside
    // the executable; the source tree is only a last-resort fallback (it holds
    // HLSL sources, not the compiled DXIL files the runtime can load).
    let shader_replace = [
        binary_directory.join("shader-replace"),
        binary_directory.parent().map(|target| target.join("shader-replace")).unwrap_or_default(),
        root.join("shader-replace"),
        root.join("shaders").join("replace"),
    ]
    .into_iter()
    .find(|path| path.is_dir());
    if let Some(path) = shader_replace {
        set_path(&mut environment, "LARP_SHADER_REPLACE", &path);
    } else {
        remove_environment.push(OsString::from("LARP_SHADER_REPLACE"));
    }

    let dlss = binary_directory.join("dlss");
    if dlss.join("nvngx_dlss.dll").is_file() {
        set_path(&mut environment, "LARP_DLSS_PATH", &dlss);
    } else {
        remove_environment.push(OsString::from("LARP_DLSS_PATH"));
    }

    let fsr = binary_directory.join("fsr");
    if fsr.join("amd_fidelityfx_loader_dx12.dll").is_file() {
        set_path(&mut environment, "LARP_FSR_PATH", &fsr);
    } else {
        remove_environment.push(OsString::from("LARP_FSR_PATH"));
    }

    let log_directory = binary_directory.join("logs");
    Ok(LaunchPlan {
        executable,
        arguments,
        working_directory: root.to_path_buf(),
        environment,
        remove_environment,
        log_directory,
    })
}

pub fn create_launch_directories(plan: &LaunchPlan, config: &LauncherConfig) -> Result<()> {
    for path in [
        &config.cache_directory,
        &config.data_directory,
        &config.pipeline_directory,
        &config.mods_directory,
        &plan.log_directory,
    ] {
        std::fs::create_dir_all(path)
            .with_context(|| format!("creating {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConsoleModel, DirectStorageOrdering, InputMode};

    fn test_paths() -> (PathBuf, LauncherConfig) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("larp-launch-plan-{}-{serial}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let binary = root.join("bin");
        let game = root.join("Game with spaces");
        std::fs::create_dir_all(&binary).unwrap();
        std::fs::create_dir_all(&game).unwrap();
        let exe = binary.join("larp.exe");
        std::fs::write(&exe, b"placeholder").unwrap();
        std::fs::write(game.join(GAME_EXE), b"placeholder").unwrap();
        let config = LauncherConfig {
            larp_executable: exe,
            game_directory: game,
            cache_directory: root.join("cache"),
            pipeline_directory: root.join("cache").join("pipelines"),
            data_directory: root.join("data"),
            console: ConsoleModel::SeriesS,
            input_mode: InputMode::KeyboardMouse,
            direct_storage_ordering: DirectStorageOrdering::Fifo,
            ..LauncherConfig::default()
        };
        (root, config)
    }

    #[test]
    fn launch_plan_passes_paths_as_single_arguments_and_does_not_pin_resolution() {
        let (root, config) = test_paths();
        let plan = build_launch_plan(&config, &root).unwrap();
        assert_eq!(plan.arguments[1], config.game_directory.join(GAME_EXE).into_os_string());
        assert!(plan.environment.contains_key(OsStr::new("LARP_GAME_DIR")));
        assert!(plan.environment.contains_key(OsStr::new("LARP_PIPELINE_CACHE_DIR")));
        assert!(plan.remove_environment.iter().any(|key| key == "LARP_RESOLUTION"));
        assert!(plan.remove_environment.iter().any(|key| key == "LARP_NATIVE_OUTPUT"));
        assert_eq!(plan.environment.get(OsStr::new("LARP_DSTORAGE_ORDERING")).unwrap(), "fifo");
        assert!(plan.environment.contains_key(OsStr::new("LARP_CONTROLS")));
        assert_eq!(plan.arguments[3], "series-s");
        assert_eq!(plan.environment.get(OsStr::new("LARP_D3D12_DRED")).unwrap(), "1");
        assert!(plan.remove_environment.iter().any(|key| key == "LARP_CARD_TIMES"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn gpu_profiling_adds_card_timestamps_without_touching_driver_profiles() {
        let (root, mut config) = test_paths();
        config.gpu_profiling = true;
        let plan = build_launch_plan(&config, &root).unwrap();
        assert_eq!(plan.environment.get(OsStr::new("LARP_CARD_TIMES")).unwrap(), "1");
        assert_eq!(plan.environment.get(OsStr::new("LARP_SESSION_WATCH")).unwrap(), "1");
        assert_eq!(plan.environment.get(OsStr::new("LARP_D3D12_DRED")).unwrap(), "1");
        assert!(!plan.environment.contains_key(OsStr::new("LARP_NV_PROFILE")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn safe_mode_disables_only_the_native_mod_loader() {
        let (root, mut config) = test_paths();
        config.mods_enabled = false;
        let plan = build_launch_plan(&config, &root).unwrap();
        assert_eq!(plan.environment.get(OsStr::new("LARP_NO_MODS")).unwrap(), "1");
        let _ = std::fs::remove_dir_all(root);
    }
}
