use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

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
    pub console: ConsoleModel,
    pub input_mode: InputMode,
    pub direct_storage_ordering: DirectStorageOrdering,
    pub mods_enabled: bool,
    /// Optional per-draw/dispatch GPU timestamps. This is diagnostic work,
    /// not an NVIDIA driver profile.
    pub gpu_profiling: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            larp_executable: PathBuf::new(),
            game_directory: PathBuf::new(),
            cache_directory: PathBuf::new(),
            pipeline_directory: PathBuf::new(),
            data_directory: PathBuf::new(),
            console: ConsoleModel::SeriesX,
            input_mode: InputMode::Automatic,
            direct_storage_ordering: DirectStorageOrdering::Weighted,
            mods_enabled: true,
            gpu_profiling: false,
        }
    }
}

impl LauncherConfig {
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

    /// A damaged launcher file is preserved as .bad; the defaults are used.
    pub fn load(path: &Path, root: &Path) -> (Self, Option<String>) {
        if !path.is_file() {
            return (Self::for_root(root), None);
        }
        match std::fs::read(path)
            .context("reading launcher settings")
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).context("parsing launcher settings"))
        {
            Ok(config) => (config, None),
            Err(error) => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let bad = path.with_file_name(format!("settings.{stamp}.bad"));
                let preserved = std::fs::rename(path, &bad).is_ok();
                let note = if preserved {
                    format!("Configurazione non valida: spostata in {}. Uso i valori predefiniti. ({error})", bad.display())
                } else {
                    format!("Configurazione non valida; uso i valori predefiniti. ({error})")
                };
                (Self::for_root(root), Some(note))
            }
        }
    }
}

pub fn launcher_config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from).map(|p| p.join(".config")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("LarpLauncher").join("settings.json")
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
    fn settings_round_trip_and_keep_the_selected_paths() {
        let root = std::env::temp_dir().join(format!("larp-launcher-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        let mut config = LauncherConfig::for_root(&root);
        config.game_directory = root.join("GTA VI");
        config.gpu_profiling = true;
        config.save(&path).unwrap();
        let (loaded, warning) = LauncherConfig::load(&path, &root);
        assert_eq!(loaded, config);
        assert!(warning.is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
