use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GAME_EXE: &str = "game_scarlett_master.exe";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsoleModel {
    SeriesS,
    #[default]
    SeriesX,
}

impl ConsoleModel {
    pub const fn argument(self) -> &'static str {
        match self {
            Self::SeriesS => "series-s",
            Self::SeriesX => "series-x",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputMode {
    #[default]
    Automatic,
    KeyboardMouse,
    Gamepad,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DirectStorageOrdering {
    #[default]
    Weighted,
    Fifo,
}

impl DirectStorageOrdering {
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Weighted => "weighted",
            Self::Fifo => "fifo",
        }
    }
}

/// Settings belonging to the launcher, not to the game's F10 settings file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub larp_executable: PathBuf,
    pub game_directory: PathBuf,
    pub cache_directory: PathBuf,
    pub pipeline_directory: PathBuf,
    pub data_directory: PathBuf,
    /// Dedicated per-package mod folder. Each mod is installed below this path.
    pub mods_directory: PathBuf,
    /// Folder containing the optional official SDL3.dll controller runtime.
    pub sdl_directory: PathBuf,
    /// Worker budget used by the offline pipeline preloader: auto/low/medium/high/max.
    pub preload_threads: String,
    /// Opt-in AMD FidelityFX FSR frame-generation swap-chain wrapper (experimental).
    pub amd_fsr_swapchain: bool,
    pub console: ConsoleModel,
    pub input_mode: InputMode,
    pub direct_storage_ordering: DirectStorageOrdering,
    pub mods_enabled: bool,
    /// Optional per-draw/dispatch GPU timestamps. This is diagnostic work,
    /// not an NVIDIA driver profile.
    pub gpu_profiling: bool,
}


fn normalize_preload_threads(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "auto" | "automatico" => "auto".to_owned(),
        "low" => "low".to_owned(),
        "medium" => "medium".to_owned(),
        "high" => "high".to_owned(),
        "max" => "max".to_owned(),
        "med" => "medium".to_owned(),
        "full" => "max".to_owned(),
        _ if value
            .parse::<usize>()
            .is_ok_and(|count| (1..=32).contains(&count)) =>
        {
            value
        }
        _ => "auto".to_owned(),
    }
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            larp_executable: PathBuf::new(),
            game_directory: PathBuf::new(),
            cache_directory: PathBuf::new(),
            pipeline_directory: PathBuf::new(),
            data_directory: PathBuf::new(),
            mods_directory: PathBuf::new(),
            sdl_directory: PathBuf::new(),
            preload_threads: "auto".to_owned(),
            amd_fsr_swapchain: false,
            console: ConsoleModel::SeriesX,
            input_mode: InputMode::Automatic,
            direct_storage_ordering: DirectStorageOrdering::Weighted,
            mods_enabled: true,
            gpu_profiling: false,
        }
    }
}

impl LauncherConfig {
    /// Fill paths introduced after an older native-settings.json was written.
    fn normalize_paths(&mut self, root: &Path) {
        if self.mods_directory.as_os_str().is_empty() {
            self.mods_directory = root.join("mods");
        }
        if self.sdl_directory.as_os_str().is_empty() {
            self.sdl_directory = root.join("controller-runtime");
        }
        self.preload_threads = normalize_preload_threads(&self.preload_threads);
    }

    pub fn for_root(root: &Path) -> Self {
        let local = user_data_root();
        let cache = local.join("cache");
        let game_directory = discover_game_directory(root).unwrap_or_default();
        Self {
            larp_executable: find_larp_executable(root).unwrap_or_default(),
            game_directory,
            cache_directory: cache.clone(),
            pipeline_directory: cache.join("pipelines"),
            data_directory: local.join("data"),
            mods_directory: root.join("mods"),
            sdl_directory: root.join("controller-runtime"),
            ..Self::default()
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("launcher settings path has no parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating launcher settings folder {}", parent.display()))?;
        let bytes = serde_json::to_vec_pretty(self).context("serializing launcher settings")?;
        let temp = path.with_extension("json.new");
        std::fs::write(&temp, bytes)
            .with_context(|| format!("writing temporary settings file {}", temp.display()))?;
        std::fs::rename(&temp, path)
            .with_context(|| format!("replacing launcher settings {}", path.display()))?;
        Ok(())
    }

    /// Loads the native config, or imports known settings from the old PowerShell launcher's
    /// settings.json. The legacy file is read-only and is never overwritten by the native app.
    pub fn load(path: &Path, root: &Path) -> (Self, Option<String>) {
        load_with_legacy(path, &legacy_launcher_config_path(), root)
    }
}

fn load_with_legacy(path: &Path, legacy_path: &Path, root: &Path) -> (LauncherConfig, Option<String>) {
    if path.is_file() {
        return match std::fs::read(path)
            .context("reading launcher settings")
            .and_then(|bytes| serde_json::from_slice::<LauncherConfig>(&bytes).context("parsing launcher settings"))
        {
            Ok(mut config) => {
                config.normalize_paths(root);
                (config, None)
            },
            Err(error) => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let bad = path.with_file_name(format!("native-settings.{stamp}.bad"));
                let preserved = std::fs::rename(path, &bad).is_ok();
                let note = if preserved {
                    format!("Configurazione nativa non valida: spostata in {}. Uso i valori predefiniti. ({error})", bad.display())
                } else {
                    format!("Configurazione nativa non valida; uso i valori predefiniti. ({error})")
                };
                (LauncherConfig::for_root(root), Some(note))
            }
        };
    }

    if legacy_path.is_file() {
        return match std::fs::read(legacy_path)
            .context("reading legacy PowerShell launcher settings")
            .and_then(|bytes| {
                let json = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
                serde_json::from_slice::<Value>(json).context("parsing legacy PowerShell launcher settings")
            })
        {
            Ok(value) => {
                let config = import_legacy_settings(&value, root);
                (
                    config,
                    Some(format!(
                        "Percorsi e opzioni compatibili importati da {}. Il file originale è rimasto invariato.",
                        legacy_path.display()
                    )),
                )
            }
            Err(error) => (
                LauncherConfig::for_root(root),
                Some(format!(
                    "Il vecchio file {} non è leggibile; è rimasto intatto e uso i valori predefiniti. ({error})",
                    legacy_path.display()
                )),
            ),
        };
    }

    (LauncherConfig::for_root(root), None)
}

fn import_legacy_settings(value: &Value, root: &Path) -> LauncherConfig {
    let mut config = LauncherConfig::for_root(root);
    for (name, destination) in [
        ("LarpExecutable", &mut config.larp_executable),
        ("GameDirectory", &mut config.game_directory),
        ("CacheDirectory", &mut config.cache_directory),
        ("PipelineDirectory", &mut config.pipeline_directory),
        ("DataDirectory", &mut config.data_directory),
    ] {
        if let Some(path) = value
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            *destination = PathBuf::from(path);
        }
    }

    if let Some(threads) = value.get("Threads").and_then(Value::as_str) {
        config.preload_threads = normalize_preload_threads(threads);
    }

    match value.get("Console").and_then(Value::as_i64) {
        Some(0) => config.console = ConsoleModel::SeriesS,
        Some(1) => config.console = ConsoleModel::SeriesX,
        _ => {}
    }
    match value.get("Input").and_then(Value::as_i64) {
        Some(0) => config.input_mode = InputMode::Automatic,
        Some(1) => config.input_mode = InputMode::KeyboardMouse,
        Some(2) => config.input_mode = InputMode::Gamepad,
        _ => {}
    }
    if let Some(ordering) = value.get("DirectStorageOrdering").and_then(Value::as_str) {
        config.direct_storage_ordering = if ordering.trim().eq_ignore_ascii_case("fifo") {
            DirectStorageOrdering::Fifo
        } else {
            DirectStorageOrdering::Weighted
        };
    }
    config.normalize_paths(root);
    config
}

/// The native app uses a separate file so the existing PowerShell launcher can keep using
/// its original settings.json without losing fields the native MVP has not imported yet.
pub fn launcher_config_path() -> PathBuf {
    config_directory().join("native-settings.json")
}

fn legacy_launcher_config_path() -> PathBuf {
    config_directory().join("settings.json")
}

fn config_directory() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from).map(|p| p.join(".config")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("LarpLauncher")
}

pub fn user_data_root() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("larp")
}

pub fn find_larp_executable(root: &Path) -> Option<PathBuf> {
    [
        "bin/larp.exe",
        "target/diag/larp.exe",
        "target/release/larp.exe",
        "target/debug/larp.exe",
        "larp.exe",
    ]
    .iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
}

pub fn find_install_root(executable: &Path) -> PathBuf {
    for candidate in executable.ancestors() {
        if candidate.join("bin/larp.exe").is_file()
            || candidate.join("target/diag/larp.exe").is_file()
            || candidate.join("target/release/larp.exe").is_file()
            || candidate.join("target/debug/larp.exe").is_file()
        {
            return candidate.to_path_buf();
        }
    }
    executable
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

pub fn discover_game_directory(root: &Path) -> Option<PathBuf> {
    let legacy = root.join("game-dir.txt");
    if let Ok(text) = std::fs::read_to_string(legacy) {
        if let Some(path) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
            let path = PathBuf::from(path.trim_matches('"'));
            if path.join(GAME_EXE).is_file() {
                return Some(path);
            }
        }
    }
    [root.to_path_buf(), root.join("game"), root.join("GTA VI")]
        .into_iter()
        .find(|path| path.join(GAME_EXE).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_arguments_match_the_runtime_cli() {
        assert_eq!(ConsoleModel::SeriesS.argument(), "series-s");
        assert_eq!(ConsoleModel::SeriesX.argument(), "series-x");
    }

    #[test]
    fn preload_thread_settings_keep_legacy_presets_and_bound_numeric_values() {
        assert_eq!(normalize_preload_threads("Automatico"), "auto");
        assert_eq!(normalize_preload_threads("HIGH"), "high");
        assert_eq!(normalize_preload_threads("32"), "32");
        assert_eq!(normalize_preload_threads("0"), "auto");
        assert_eq!(normalize_preload_threads("64"), "auto");
    }

    #[test]
    fn settings_round_trip_and_keep_the_selected_paths() {
        let root = std::env::temp_dir().join(format!("larp-launcher-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("native-settings.json");
        let legacy = root.join("settings.json");
        let mut config = LauncherConfig::for_root(&root);
        config.game_directory = root.join("GTA VI");
        config.gpu_profiling = true;
        config.save(&path).unwrap();
        let (loaded, warning) = load_with_legacy(&path, &legacy, &root);
        assert_eq!(loaded, config);
        assert!(warning.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn imports_known_power_shell_settings_without_modifying_the_legacy_file() {
        let root = std::env::temp_dir().join(format!("larp-launcher-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let native = root.join("native-settings.json");
        let legacy = root.join("settings.json");
        let raw = r#"{
            "LarpExecutable": "C:\\Larp\\bin\\larp.exe",
            "GameDirectory": "D:\\Games\\GTA VI",
            "CacheDirectory": "E:\\LarpCache",
            "PipelineDirectory": "F:\\PSO",
            "DataDirectory": "G:\\LarpData",
            "Console": 0,
            "Input": 1,
            "DirectStorageOrdering": "fifo",
            "OutputResolution": "2560x1440",
            "Threads": "32"
        }"#;
        // Windows PowerShell 5 writes JSON with a UTF-8 BOM when using Set-Content -Encoding UTF8.
        let raw_with_bom = format!("\u{FEFF}{raw}");
        std::fs::write(&legacy, raw_with_bom.as_bytes()).unwrap();

        let (config, note) = load_with_legacy(&native, &legacy, &root);
        assert_eq!(config.larp_executable, PathBuf::from(r"C:\Larp\bin\larp.exe"));
        assert_eq!(config.game_directory, PathBuf::from(r"D:\Games\GTA VI"));
        assert_eq!(config.cache_directory, PathBuf::from(r"E:\LarpCache"));
        assert_eq!(config.pipeline_directory, PathBuf::from(r"F:\PSO"));
        assert_eq!(config.data_directory, PathBuf::from(r"G:\LarpData"));
        assert_eq!(config.console, ConsoleModel::SeriesS);
        assert_eq!(config.input_mode, InputMode::KeyboardMouse);
        assert_eq!(config.direct_storage_ordering, DirectStorageOrdering::Fifo);
        assert_eq!(config.preload_threads, "32");
        assert!(note.unwrap().contains("rimasto invariato"));

        config.save(&native).unwrap();
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), raw_with_bom);
        assert!(native.is_file());
        let _ = std::fs::remove_dir_all(root);
    }
}
