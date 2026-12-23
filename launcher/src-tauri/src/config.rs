use std::{
    collections::{HashSet, VecDeque},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::settings::{self, DEFAULT, SETTINGS};

pub const GAME_EXE: &str = "game_scarlett_master.exe";
pub const THEME_TOKENS: &[&str] = &[
    "bg",
    "bg-elevated",
    "surface",
    "surface-hover",
    "border",
    "border-strong",
    "fg",
    "fg-muted",
    "fg-subtle",
    "accent",
    "accent-fg",
    "ok",
    "warn",
    "danger",
];

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Paths {
    pub game_dir: PathBuf,
    pub larp_exe: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub pipeline_cache_dir: PathBuf,
    pub fsr_dir: PathBuf,
    pub dlss_dir: PathBuf,
    pub bindings: PathBuf,
    pub shader_replace: PathBuf,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LaunchOptions {
    pub console: String,
    pub resolution: String,
    pub skip_intro: bool,
    pub stream_budget: Option<u64>,
    pub card_budget: Option<u64>,
    pub kept_mips_mb: Option<u64>,
    pub ultimate_edition: bool,
    pub vice_city_pack: bool,
    pub dlss_preset: String,
    pub dlss_int8: String,
    pub rt: String,
    pub mip_bias: Option<f32>,
    /// Use the renderer's CPU-aware worker default unless the manual count is selected.
    pub subrender_auto: bool,
    pub subrender_workers: u8,
    pub lazy_pipelines: bool,
    pub perf_overlay: bool,
    pub hide_pipeline_banner: bool,
    pub auto_minimize: bool,
    pub game_language: String,
    pub ultrawide: bool,
    pub allow_tearing: bool,
    pub vsync: bool,
    pub async_compute: bool,
    pub weather_fix: bool,
    pub ds_triggers: bool,
    pub ds_trigger_strength: String,
    pub ds_lightbar: String,
    pub ds_haptics: bool,
    pub dstorage_cache_gb: Option<u64>,
    /// DirectStorage read ordering: current weighted fairness or real-time FIFO.
    pub dstorage_ordering: String,
    pub use_mfg_unlocker: bool,
    pub mfg_unlocker: PathBuf,
    pub amd_fsr_fg_proxy: bool,
    pub pipeline_hold_drawn: bool,
    pub anti_lag2: bool,
    pub descriptor_stripes: u8,
    pub preload_threads: String,
    /// Runtime tracing: normal, every instrumented trace event, or off.
    pub log_mode: String,
}

fn migrate_log_mode(mode: &mut String) -> bool {
    if mode.eq_ignore_ascii_case("all") {
        *mode = "ultimate".into();
        true
    } else {
        false
    }
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            console: "series-s".into(),
            resolution: DEFAULT.into(),
            skip_intro: true,
            stream_budget: None,
            card_budget: None,
            kept_mips_mb: None,
            ultimate_edition: false,
            vice_city_pack: false,
            dlss_preset: DEFAULT.into(),
            dlss_int8: "off".into(),
            rt: "hardware".into(),
            mip_bias: None,
            subrender_auto: true,
            subrender_workers: 6,
            lazy_pipelines: false,
            perf_overlay: false,
            hide_pipeline_banner: false,
            auto_minimize: true,
            game_language: "auto".into(),
            ultrawide: false,
            allow_tearing: true,
            vsync: false,
            async_compute: true,
            weather_fix: false,
            ds_triggers: true,
            ds_trigger_strength: "strong".into(),
            ds_lightbar: "dynamic".into(),
            ds_haptics: true,
            dstorage_cache_gb: None,
            dstorage_ordering: "weighted".into(),
            use_mfg_unlocker: false,
            mfg_unlocker: PathBuf::new(),
            amd_fsr_fg_proxy: false,
            pipeline_hold_drawn: false,
            anti_lag2: false,
            descriptor_stripes: 0,
            preload_threads: "automatic".into(),
            log_mode: "normal".into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Theme {
    pub preset: String,
    pub colors: settings::Values,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            preset: "ember".into(),
            colors: Default::default(),
        }
    }
}

/// Use the Windows display language, which may differ from the regional format.
pub fn system_language() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
        let mut name = [0u16; 85];
        // SAFETY: the default sort ID is zero. The binding supplies the buffer length.
        let n = unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), Some(&mut name), 0) };
        if n > 1 {
            return String::from_utf16(&name[..n as usize - 1]).ok();
        }
    }
    None
}

fn default_language() -> String {
    "auto".into()
}

pub const SUPPORTED_LANGUAGES: &[&str] = &[
    "auto", "ar", "en", "zh-CN", "zh-TW", "es", "pt-BR", "fr", "de", "ru", "it", "pl", "tr", "ko",
];

pub const SUPPORTED_GAME_LANGUAGES: &[&str] = &[
    "auto", "en-US", "fr-FR", "de-DE", "it-IT", "es-ES", "es-MX", "pt-BR", "pt-PT", "ru-RU",
    "pl-PL", "ko-KR", "zh-CN", "zh-TW",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Config {
    pub paths: Paths,
    pub launch: LaunchOptions,
    pub theme: Theme,
    #[serde(default = "default_language")]
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            paths: Paths::default(),
            launch: LaunchOptions::default(),
            theme: Theme::default(),
            language: default_language(),
        }
    }
}

impl Config {
    pub fn initial(base: &Path) -> Self {
        let from_env = |key| {
            env::var_os(key)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let cwd = env::current_dir().ok();
        let launcher = env::current_exe().ok();
        let beside = launcher.as_deref().and_then(Path::parent);
        let game_dir = from_env("LARP_GAME_DIR")
            .or_else(|| {
                [cwd.as_deref(), beside, beside.and_then(Path::parent)]
                    .into_iter()
                    .flatten()
                    .find(|dir| dir.join(GAME_EXE).is_file())
                    .map(Path::to_owned)
            })
            .unwrap_or_default();
        let larp_exe = [beside, cwd.as_deref(), Some(game_dir.as_path())]
            .into_iter()
            .flatten()
            .filter(|dir| !dir.as_os_str().is_empty())
            .flat_map(|dir| {
                [
                    dir.join("larp.exe"),
                    dir.join("bin").join("larp.exe"),
                    dir.join("vodka.exe"),
                    dir.join("bin").join("vodka.exe"),
                ]
            })
            .find(|file| file.is_file())
            .unwrap_or_default();
        let bindings = from_env("LARP_MNK_BINDINGS").unwrap_or_else(|| {
            let file = game_dir.join("bindings.ini");
            if file.is_absolute() && file.is_file() {
                file
            } else {
                PathBuf::new()
            }
        });
        let data_dir = from_env("LARP_DATA_DIR").unwrap_or_else(|| {
            let packaged = game_dir.join("data");
            if packaged.is_absolute() && packaged.is_dir() {
                packaged
            } else {
                base.join("data")
            }
        });
        let cache_dir = from_env("LARP_CACHE_DIR").unwrap_or_else(|| base.join("cache"));
        let pipeline_cache_dir = from_env("LARP_PIPELINE_CACHE_DIR")
            .unwrap_or_else(|| cache_dir.join("pipelines"));
        Self {
            paths: Paths {
                game_dir,
                larp_exe,
                data_dir,
                bindings,
                cache_dir,
                pipeline_cache_dir,
                fsr_dir: from_env("LARP_FSR_PATH").unwrap_or_default(),
                dlss_dir: from_env("LARP_DLSS_PATH").unwrap_or_default(),
                shader_replace: from_env("LARP_SHADER_REPLACE").unwrap_or_default(),
            },
            ..Self::default()
        }
    }

    pub fn load(base: &Path) -> Result<Self> {
        let path = base.join("launcher-config.json");
        match fs::read(&path) {
            Ok(bytes) => {
                let mut config: Self = serde_json::from_slice(&bytes)
                    .with_context(|| format!("Reading {}", path.display()))?;
                let beside = env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(Path::to_owned));
                let mut dirty = migrate_core_exe(&mut config.paths, beside.as_deref());
                dirty |= migrate_log_mode(&mut config.launch.log_mode);
                if config.paths.pipeline_cache_dir.as_os_str().is_empty() {
                    config.paths.pipeline_cache_dir = if config.paths.cache_dir.as_os_str().is_empty() {
                        base.join("cache").join("pipelines")
                    } else {
                        config.paths.cache_dir.join("pipelines")
                    };
                    dirty = true;
                }
                let clamped = config.launch.subrender_workers.clamp(5, 8);
                if clamped != config.launch.subrender_workers {
                    config.launch.subrender_workers = clamped;
                    dirty = true;
                }
                if config.launch.rt != "hardware" {
                    config.launch.rt = "hardware".into();
                    dirty = true;
                }
                if !SUPPORTED_LANGUAGES.contains(&config.language.as_str()) {
                    config.language = default_language();
                    dirty = true;
                }
                if !SUPPORTED_GAME_LANGUAGES.contains(&config.launch.game_language.as_str()) {
                    config.launch.game_language = "auto".into();
                    dirty = true;
                }
                if dirty {
                    let _ = config.save(base);
                }
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::initial(base)),
            Err(error) => Err(error).with_context(|| format!("Opening {}", path.display())),
        }
    }

    pub fn save(&self, base: &Path) -> Result<()> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        settings::atomic_write(&base.join("launcher-config.json"), &bytes)
    }

    pub fn validate(&self) -> Result<()> {
        let options = &self.launch;
        ensure!(
            matches!(options.console.as_str(), "series-x" | "series-s"),
            "Choose a console"
        );
        ensure!(
            options.resolution == DEFAULT
                || SETTINGS.iter().any(|def| {
                    def.key == "resolution"
                        && def
                            .choices
                            .iter()
                            .any(|choice| choice.text == options.resolution)
                }),
            "Choose a supported resolution"
        );
        ensure!(
            matches!(
                options.dlss_preset.as_str(),
                "default" | "M" | "L" | "K" | "J" | "E" | "D" | "C" | "B" | "A"
            ),
            "Choose a supported DLSS preset"
        );
        ensure!(
            matches!(
                options.dlss_int8.as_str(),
                "off"
                    | "auto-precision"
                    | "auto-performance"
                    | "m-int8"
                    | "m-perf"
                    | "l-int8"
                    | "l-perf"
            ),
            "Choose a supported DLSS INT8 mode"
        );
        ensure!(
            matches!(options.rt.as_str(), "hardware" | "off"),
            "Choose a ray tracing mode"
        );
        ensure!(
            SUPPORTED_LANGUAGES.contains(&self.language.as_str()),
            "Choose a supported launcher language"
        );
        ensure!(
            SUPPORTED_GAME_LANGUAGES.contains(&options.game_language.as_str()),
            "Choose a supported game language"
        );
        ensure!(
            options.mip_bias.is_none_or(f32::is_finite),
            "Mip bias must be a finite number"
        );
        ensure!(
            (5..=8).contains(&options.subrender_workers),
            "Subrender workers must be between 5 and 8"
        );
        ensure!(options.descriptor_stripes <= 2, "Choose descriptor stripe mode 0, 1 or 2");
        ensure!(matches!(options.preload_threads.as_str(), "automatic" | "low" | "medium"), "Choose automatic, low or medium preload threads");
        ensure!(matches!(options.log_mode.as_str(), "normal" | "ultimate" | "off"), "Choose Disabled, Normal or Ultimate logging");
        ensure!(matches!(options.dstorage_ordering.as_str(), "weighted" | "fifo"), "Choose Weighted or FIFO DirectStorage ordering");
        for (label, value) in [
            ("Stream budget", options.stream_budget),
            ("Card budget", options.card_budget),
        ] {
            ensure!(
                value.is_none_or(|amount| (1..=(u64::MAX >> 20)).contains(&amount)),
                "{label} must be a positive number of MB"
            );
        }
        ensure!(
            options
                .dstorage_cache_gb
                .is_none_or(|amount| amount <= (u64::MAX >> 30)),
            "DirectStorage cache cap is too large"
        );
        ensure!(
            matches!(
                self.theme.preset.as_str(),
                "ember" | "obsidian" | "paper" | "zinc" | "chalk"
            ),
            "Unknown theme"
        );
        for (key, value) in &self.theme.colors {
            let digits = value.strip_prefix('#').unwrap_or("");
            ensure!(
                THEME_TOKENS.contains(&key.as_str())
                    && digits.len() == 6
                    && digits.bytes().all(|digit| digit.is_ascii_hexdigit()),
                "Invalid theme color {key}"
            );
        }
        Ok(())
    }
}


/// Fill missing or stale launcher paths without replacing valid user-selected paths.
/// The directory scan is deliberately explicit and bounded: it only runs when the
/// user presses Detect Paths in the launcher.
pub fn detect_paths(paths: &mut Paths, base: &Path) -> bool {
    let mut changed = false;
    let mut anchors = discovery_anchors(base);
    // When the core was selected manually, its installation folder is another
    // high-confidence place to look for the game and adjacent runtimes.
    if let Some(parent) = paths.larp_exe.parent().filter(|path| path.is_dir()) {
        let parent = parent.to_owned();
        if !anchors.contains(&parent) {
            anchors.insert(0, parent);
        }
    }

    if !valid_game_dir(&paths.game_dir) {
        if let Some(found) = discover_game_dir(&paths.game_dir, &anchors) {
            paths.game_dir = found;
            changed = true;
        }
    }

    if paths.larp_exe.as_os_str().is_empty()
        || !paths.larp_exe.is_file()
        || is_launcher_exe(&paths.larp_exe)
    {
        if let Some(found) = discover_larp_exe(&anchors) {
            paths.larp_exe = found;
            changed = true;
        }
    }

    if (paths.bindings.as_os_str().is_empty() || !paths.bindings.is_file())
        && valid_game_dir(&paths.game_dir)
    {
        let candidate = paths.game_dir.join("bindings.ini");
        if candidate.is_file() {
            paths.bindings = canonical_or_original(candidate);
            changed = true;
        }
    }

    let local_data = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| base.to_owned());
    if paths.data_dir.as_os_str().is_empty() {
        paths.data_dir = local_data.join("larp").join("data");
        changed = true;
    }
    if paths.cache_dir.as_os_str().is_empty() {
        paths.cache_dir = local_data.join("larp").join("cache");
        changed = true;
    }
    if paths.pipeline_cache_dir.as_os_str().is_empty() {
        paths.pipeline_cache_dir = paths.cache_dir.join("pipelines");
        changed = true;
    }

    let binary_dir = paths.larp_exe.parent().map(Path::to_owned);
    if paths.dlss_dir.as_os_str().is_empty() || !paths.dlss_dir.is_dir() {
        let mut candidates = Vec::new();
        if let Some(dir) = binary_dir.as_deref() {
            candidates.push(dir.join("dlss"));
        }
        for root in &anchors {
            candidates.extend([root.join("bin").join("dlss"), root.join("dlss")]);
        }
        if let Some(found) = first_existing_dir(candidates) {
            paths.dlss_dir = found;
            changed = true;
        }
    }

    if paths.shader_replace.as_os_str().is_empty() || !paths.shader_replace.is_dir() {
        let mut candidates = Vec::new();
        if let Some(dir) = binary_dir.as_deref() {
            candidates.push(dir.join("shader-replace"));
        }
        for root in &anchors {
            candidates.extend([
                root.join("bin").join("shader-replace"),
                root.join("target").join("shader-replace"),
                root.join("shaders").join("replace"),
                root.join("shader-replace"),
            ]);
        }
        if let Some(found) = first_existing_dir(candidates) {
            paths.shader_replace = found;
            changed = true;
        }
    }

    if paths.fsr_dir.as_os_str().is_empty() || !paths.fsr_dir.is_dir() {
        let mut candidates = Vec::new();
        if let Some(dir) = binary_dir.as_deref() {
            candidates.push(dir.join("fsr"));
        }
        for root in &anchors {
            candidates.extend([root.join("bin").join("fsr"), root.join("fsr")]);
        }
        if let Some(found) = first_existing_dir(candidates) {
            paths.fsr_dir = found;
            changed = true;
        }
    }

    changed
}

fn discovery_anchors(base: &Path) -> Vec<PathBuf> {
    let mut anchors = Vec::new();
    let seeds = [
        env::current_dir().ok(),
        env::current_exe().ok().and_then(|path| path.parent().map(Path::to_owned)),
        Some(base.to_owned()),
    ];
    for seed in seeds.into_iter().flatten() {
        for ancestor in seed.ancestors().take(7) {
            let path = ancestor.to_owned();
            if !anchors.contains(&path) {
                anchors.push(path);
            }
        }
    }
    anchors
}

fn canonical_or_original(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

fn valid_game_dir(path: &Path) -> bool {
    path.join(GAME_EXE).is_file()
}

fn first_existing_dir(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    candidates
        .into_iter()
        .find(|path| path.is_dir())
        .map(canonical_or_original)
}

fn discover_larp_exe(anchors: &[PathBuf]) -> Option<PathBuf> {
    for root in anchors {
        for relative in [
            Path::new("bin/larp.exe"),
            Path::new("target/diag/larp.exe"),
            Path::new("target/release/larp.exe"),
            Path::new("target/debug/larp.exe"),
            Path::new("larp.exe"),
        ] {
            let candidate = root.join(relative);
            if candidate.is_file() && !is_launcher_exe(&candidate) {
                return Some(canonical_or_original(candidate));
            }
        }
    }
    None
}

fn discover_game_dir(saved: &Path, anchors: &[PathBuf]) -> Option<PathBuf> {
    if valid_game_dir(saved) {
        return Some(canonical_or_original(saved.to_owned()));
    }

    let mut direct = Vec::new();
    for root in anchors {
        direct.extend([root.clone(), root.join("game"), root.join("GTA VI")]);
        let legacy = root.join("game-dir.txt");
        if let Ok(contents) = fs::read_to_string(legacy) {
            if let Some(line) = contents.lines().map(str::trim).find(|line| !line.is_empty()) {
                let candidate = PathBuf::from(line.trim_matches('"'));
                direct.push(if candidate.is_absolute() { candidate } else { root.join(candidate) });
            }
        }
    }
    if let Some(found) = direct.into_iter().find(|path| valid_game_dir(path)) {
        return Some(canonical_or_original(found));
    }

    let home = env::var_os("USERPROFILE").map(PathBuf::from);
    let mut roots = Vec::new();
    if let Some(home) = home {
        roots.extend([
            home.join("Games"),
            home.join("Documents").join("Games"),
            home.join("Downloads"),
            home.join("Desktop"),
        ]);
    }
    if let Some(program_files) = env::var_os("ProgramFiles").map(PathBuf::from) {
        roots.push(program_files.join("Rockstar Games"));
    }
    if let Some(program_files_x86) = env::var_os("ProgramFiles(x86)").map(PathBuf::from) {
        roots.push(program_files_x86.join("Rockstar Games"));
    }

    // Search only plausible game-library roots, never the entire filesystem.
    for letter in b'C'..=b'Z' {
        let drive = PathBuf::from(format!("{}:\\", letter as char));
        if drive.is_dir() {
            roots.extend([
                drive.join("Games"),
                drive.join("GameDumps"),
                drive.join("Rockstar Games"),
            ]);
        }
    }

    let mut queue: VecDeque<(PathBuf, u8)> = VecDeque::new();
    let mut seen = HashSet::new();
    for root in roots {
        if root.is_dir() && seen.insert(root.clone()) {
            queue.push_back((root, 0));
        }
    }
    let skip = [
        "Windows", "ProgramData", "AppData", "System Volume Information",
        "$Recycle.Bin", "node_modules", ".git", "target",
    ];
    let mut visited = 0usize;
    while let Some((directory, depth)) = queue.pop_front() {
        visited += 1;
        if valid_game_dir(&directory) {
            return Some(canonical_or_original(directory));
        }
        if visited >= 1200 || depth >= 4 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if !kind.is_dir() || kind.is_symlink() {
                continue;
            }
            if entry.file_name().to_str().is_some_and(|name| skip.contains(&name)) {
                continue;
            }
            if seen.insert(path.clone()) {
                queue.push_back((path, depth + 1));
            }
        }
        if visited >= 1200 {
            break;
        }
    }
    None
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "Choose an absolute path");
    // Keep the user-facing Windows path syntax for arguments and environment variables.
    Ok(path.to_owned())
}

fn is_in_source_tree(path: &Path) -> bool {
    path.ancestors().any(|dir| dir.join(".larp-root").is_file())
}

pub fn writable_dir(path: &Path) -> Result<PathBuf> {
    let path = absolute(path)?;
    let parent = path
        .ancestors()
        .find(|dir| dir.exists())
        .context("This drive does not exist")?;
    let resolved = parent.canonicalize()?;
    ensure!(resolved.is_dir(), "{} is a file", parent.display());
    ensure!(
        !is_in_source_tree(&resolved),
        "Choose a folder outside the LARP source tree"
    );
    Ok(path)
}

pub fn data_dir(path: &Path) -> Result<PathBuf> {
    let dir = writable_dir(path)?;
    writable_dir(&dir.join("7952987A"))?;
    Ok(dir)
}

pub fn is_launcher_exe(path: &Path) -> bool {
    let by_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            n.eq_ignore_ascii_case("vodka-launcher.exe")
                || n.eq_ignore_ascii_case("larp-launcher.exe")
        });
    if by_name {
        return true;
    }
    if let (Ok(given), Ok(current)) = (path.canonicalize(), std::env::current_exe().and_then(|p| p.canonicalize())) {
        return given == current;
    }
    false
}

pub fn validate_path(key: &str, path: &Path) -> Result<()> {
    match key {
        "gameDir" => {
            ensure!(
                absolute(path)?.join(GAME_EXE).is_file(),
                "Select the folder containing {GAME_EXE}"
            );
        }
        "larpExe" => {
            ensure!(
                absolute(path)?.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
                "Select the LARP/VODKA core executable (larp.exe or vodka.exe)"
            );
            ensure!(
                !is_launcher_exe(path),
                "That is the launcher itself. Select larp.exe or vodka.exe instead."
            );
        }
        "dataDir" => {
            data_dir(path)?;
        }
        "cacheDir" => {
            writable_dir(path)?;
        }
        "pipelineCacheDir" => {
            writable_dir(path)?;
        }
        "fsrDir" => {
            ensure!(path.as_os_str().is_empty() || absolute(path)?.is_dir(), "Select an existing AMD FidelityFX runtime folder");
        }
        "dlssDir" => {
            ensure!(path.as_os_str().is_empty() || absolute(path)?.is_dir(), "Select an existing NVIDIA DLSS runtime folder");
        }
        "shaderReplace" => {
            ensure!(
                path.as_os_str().is_empty() || absolute(path)?.is_dir(),
                "Select a shader replacement folder"
            );
        }
        "bindings" | "mfgUnlocker" => {
            let ext = if key == "bindings" { "ini" } else { "dll" };
            ensure!(
                path.as_os_str().is_empty()
                    || (absolute(path)?.is_file()
                        && path
                            .extension()
                            .is_some_and(|given| given.eq_ignore_ascii_case(ext))),
                "Select an existing .{ext} file"
            );
        }
        _ => anyhow::bail!("Unknown path field"),
    }
    Ok(())
}

pub fn migrate_core_exe(paths: &mut Paths, beside: Option<&Path>) -> bool {
    // When importing a VODKA launcher config, prefer this fork's AMD-capable
    // larp.exe beside the old vodka.exe. Keep an existing custom executable.
    let is_upstream_name = paths
        .larp_exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("vodka.exe"));
    if is_upstream_name
        && let Some(parent) = paths.larp_exe.parent()
    {
        let sibling = parent.join("larp.exe");
        if sibling.is_file() {
            paths.larp_exe = sibling;
            return true;
        }
    }
    if (paths.larp_exe.as_os_str().is_empty() || !paths.larp_exe.is_file())
        && let Some(dir) = beside
    {
        let beside_larp = dir.join("larp.exe");
        if beside_larp.is_file() {
            paths.larp_exe = beside_larp;
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlss_int8_defaults_to_off_and_validates_modes() {
        let mut config: Config =
            serde_json::from_str(r#"{"launch": {"dlssPreset": "K"}}"#).unwrap();
        assert_eq!(config.launch.dlss_int8, "off");
        for mode in [
            "off",
            "auto-precision",
            "auto-performance",
            "m-int8",
            "m-perf",
            "l-int8",
            "l-perf",
        ] {
            config.launch.dlss_int8 = mode.into();
            config.validate().unwrap();
        }
        config.launch.dlss_int8 = "unsupported".into();
        assert_eq!(
            config.validate().unwrap_err().to_string(),
            "Choose a supported DLSS INT8 mode"
        );
    }

    #[test]
    fn runtime_log_mode_defaults_to_normal_and_validates_all_modes() {
        let mut config: Config = serde_json::from_str(r#"{"launch": {}}"#).unwrap();
        assert_eq!(config.launch.log_mode, "normal");
        for mode in ["off", "normal", "ultimate"] {
            config.launch.log_mode = mode.into();
            config.validate().unwrap();
        }
        config.launch.log_mode = "verbose-ish".into();
        assert_eq!(config.validate().unwrap_err().to_string(), "Choose Disabled, Normal or Ultimate logging");
    }

    #[test]
    fn legacy_all_log_mode_migrates_to_ultimate() {
        let mut mode = "all".to_owned();
        assert!(migrate_log_mode(&mut mode));
        assert_eq!(mode, "ultimate");
        assert!(!migrate_log_mode(&mut mode));
    }

    #[test]
    fn launcher_language_follows_windows_unless_explicitly_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launcher-config.json");
        for (json, expected) in [
            ("{}", "auto"),
            (r#"{"language":"en"}"#, "en"),
            (r#"{"language":"ar"}"#, "ar"),
            (r#"{"language":"unknown"}"#, "auto"),
        ] {
            fs::write(&path, json).unwrap();
            let config = Config::load(dir.path()).unwrap();
            assert_eq!(config.language, expected);
            assert_eq!(config.launch.game_language, "auto");
            config.validate().unwrap();
        }
    }

    #[test]
    fn migrates_legacy_rt_off_to_hardware() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("launcher-config.json"),
            r#"{"launch": {"rt": "off"}}"#,
        )
        .unwrap();
        let loaded = Config::load(dir.path()).unwrap();
        assert_eq!(loaded.launch.rt, "hardware");
    }

    #[test]
    fn migrates_upstream_vodka_path_to_local_larp_exe() {
        let dir = tempfile::tempdir().unwrap();
        let vodka = dir.path().join("vodka.exe");
        let larp = dir.path().join("larp.exe");
        fs::write(&vodka, b"upstream").unwrap();
        fs::write(&larp, b"amd-capable").unwrap();
        let mut paths = Paths {
            larp_exe: vodka,
            ..Paths::default()
        };
        assert!(migrate_core_exe(&mut paths, None));
        assert_eq!(paths.larp_exe, larp);
    }

    #[test]
    fn keeps_an_existing_custom_core_path() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom-larp.exe");
        fs::write(&custom, b"custom").unwrap();
        fs::write(dir.path().join("larp.exe"), b"local").unwrap();
        let mut paths = Paths { larp_exe: custom.clone(), ..Paths::default() };
        assert!(!migrate_core_exe(&mut paths, Some(dir.path())));
        assert_eq!(paths.larp_exe, custom);
    }

    #[test]
    fn config_round_trips_paths_launch_and_palette() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::initial(dir.path());
        config.launch.resolution = "2560x1440".into();
        config.launch.card_budget = Some(6144);
        config.theme.preset = "paper".into();
        config
            .theme
            .colors
            .insert("accent".into(), "#333333".into());
        config.save(dir.path()).unwrap();
        assert_eq!(Config::load(dir.path()).unwrap(), config);
        config
            .theme
            .colors
            .insert("accent".into(), "#xyzxyz".into());
        assert!(config.save(dir.path()).is_err());
        assert_eq!(
            Config::load(dir.path()).unwrap().theme.colors["accent"],
            "#333333"
        );
    } 
    #[test]
    fn automatic_discovery_finds_game_core_and_optional_runtime_folders() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let game = root.join("GTA VI");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join(GAME_EXE), b"game").unwrap();

        let core = root.join("target").join("release").join("larp.exe");
        fs::create_dir_all(core.parent().unwrap()).unwrap();
        fs::write(&core, b"larp").unwrap();

        let shader_replace = root.join("shader-replace");
        let fsr = root.join("fsr");
        fs::create_dir_all(&shader_replace).unwrap();
        fs::create_dir_all(&fsr).unwrap();

        let anchors = vec![root.to_owned()];
        assert_eq!(
            discover_game_dir(Path::new(""), &anchors),
            Some(canonical_or_original(game))
        );
        assert_eq!(
            discover_larp_exe(&anchors),
            Some(canonical_or_original(core))
        );
        assert_eq!(
            first_existing_dir([root.join("missing"), shader_replace.clone()]),
            Some(canonical_or_original(shader_replace))
        );
        assert!(fsr.is_dir());
    }

    #[test]
    fn path_detection_does_not_replace_valid_custom_paths() {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("custom-game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join(GAME_EXE), b"game").unwrap();
        let core = temp.path().join("custom-core.exe");
        fs::write(&core, b"custom").unwrap();
        let cache = temp.path().join("custom-cache");
        let data = temp.path().join("custom-data");
        let pipelines = temp.path().join("custom-pipelines");

        let mut paths = Paths {
            game_dir: game.clone(),
            larp_exe: core.clone(),
            cache_dir: cache.clone(),
            data_dir: data.clone(),
            pipeline_cache_dir: pipelines.clone(),
            ..Paths::default()
        };
        let _ = detect_paths(&mut paths, temp.path());
        assert_eq!(paths.game_dir, game);
        assert_eq!(paths.larp_exe, core);
        assert_eq!(paths.cache_dir, cache);
        assert_eq!(paths.data_dir, data);
        assert_eq!(paths.pipeline_cache_dir, pipelines);
    }

}
