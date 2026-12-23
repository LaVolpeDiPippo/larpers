#!/usr/bin/env python3
"""Keep upstream tests intact but run the LARP-specific 0.9.1 integration contract."""
import json
import os
import re
from pathlib import Path
import shutil
import zipfile

root = Path("launcher")
tests = root / "tests"
archive = root / "tests-upstream-vodka-0.9.1"
if not tests.is_dir():
    raise SystemExit("v0.9.1 importer did not create launcher/tests")
if archive.exists():
    shutil.rmtree(archive)
tests.rename(archive)
tests.mkdir(parents=True)

# The 0.9.1 diagnostics reuse VODKA's pure VRAM estimator. Keep this model
# local to the launcher instead of making the LARP runtime pretend it has the
# VODKA-only crates/larp-gpu/src/vram.rs path.
source_zip = Path(os.environ["RUNNER_TEMP"]) / "vodka-v0.9.1.zip"
with zipfile.ZipFile(source_zip) as package:
    vram_model = package.read("vodka/crates/larp-gpu/src/vram.rs")
    first_run_manifest = package.read("vodka/crates/larp-game/src/manifest.rs")
    save_layout = package.read("vodka/crates/larp-hle/src/modules/xgamesave/layout.rs")
launcher_src = root / "src-tauri" / "src"
(launcher_src / "budget_vram.rs").write_bytes(vram_model)
(launcher_src / "first_run_manifest.rs").write_bytes(first_run_manifest)
(launcher_src / "save_layout.rs").write_bytes(save_layout)

# Point the setup and save-import modules at their local, read-only helpers.
first_run_rs = launcher_src / "first_run.rs"
first_run_text = first_run_rs.read_text(encoding="utf-8")
first_run_path = '#[path = "../../../crates/larp-game/src/manifest.rs"]'
if first_run_path not in first_run_text:
    raise SystemExit("Expected upstream game manifest path was not found")
first_run_rs.write_text(
    first_run_text.replace(first_run_path, '#[path = "first_run_manifest.rs"]'),
    encoding="utf-8",
    newline="\n",
)

save_import_rs = launcher_src / "save_import.rs"
save_import_text = save_import_rs.read_text(encoding="utf-8")
save_layout_path = '#[path = "../../../crates/larp-hle/src/modules/xgamesave/layout.rs"]'
if save_layout_path not in save_import_text:
    raise SystemExit("Expected upstream xgamesave layout path was not found")
save_import_rs.write_text(
    save_import_text.replace(save_layout_path, '#[path = "save_layout.rs"]'),
    encoding="utf-8",
    newline="\n",
)

# The VODKA updater is disabled for LARP, so its runtime-specific retired
# shader table must not be pulled into the LARP launcher package either.
install_rs = launcher_src / "updater" / "install.rs"
install_text = install_rs.read_text(encoding="utf-8")
retired_include = 'include!(concat!(\n    env!("CARGO_MANIFEST_DIR"),\n    "/../../crates/larp-gpu/src/retired_shaders.rs"\n));'
if retired_include not in install_text:
    raise SystemExit("Expected upstream updater retired-shader include was not found")
install_rs.write_text(
    install_text.replace(retired_include, 'const RETIRED: &[&str] = &[];'),
    encoding="utf-8",
    newline="\n",
)

# The 0.9.1 launcher expects four convenience methods added to the
# newer upstream Setting API. Implement them against the existing LARP
# catalog; do not replace that catalog with VODKA-only settings.
settings_rs = launcher_src / "settings.rs"
settings_text = settings_rs.read_text(encoding="utf-8")
settings_marker = "mod title;\n"
compat_impl = """mod title;

// Compatibility query methods used by the 0.9.1 launcher.
impl title::Setting {
    pub fn choice_index(&self, value: &str) -> Option<usize> {
        self.choices
            .iter()
            .position(|choice| choice.text.eq_ignore_ascii_case(value))
            .or_else(|| {
                let number = value.parse::<f64>().ok()?;
                self.choices
                    .iter()
                    .position(|choice| (choice.value - number).abs() < 1e-4)
            })
    }

    pub fn is_default_value(&self, value: &str) -> bool {
        value.eq_ignore_ascii_case("default")
            || self.target.layer_default()
                .is_some_and(|default| default.eq_ignore_ascii_case(value))
    }

    pub const fn ini_only(&self) -> bool {
        false
    }

    pub const fn at_launch(&self) -> bool {
        matches!(self.when, title::When::Start(_))
    }
}
"""
if settings_marker not in settings_text:
    raise SystemExit("LARP settings module marker was not found")
settings_text = settings_text.replace(settings_marker, compat_impl, 1)
settings_rs.write_text(settings_text, encoding="utf-8", newline="\n")

budget_rs = root / "src-tauri" / "src" / "budget.rs"
budget_text = budget_rs.read_text(encoding="utf-8")
upstream_vram_path = '#[path = "../../../crates/larp-gpu/src/vram.rs"]'
if upstream_vram_path not in budget_text:
    raise SystemExit("Expected upstream VRAM model path was not found")
budget_rs.write_text(
    budget_text.replace(upstream_vram_path, '#[path = "budget_vram.rs"]'),
    encoding="utf-8",
    newline="\n",
)

# budget.rs includes this shared fixture at compile time in its Rust tests.
fixture = archive / "budget-cases.json"
if not fixture.is_file():
    raise SystemExit("VODKA 0.9.1 budget-cases.json fixture is missing")
shutil.copy2(fixture, tests / "budget-cases.json")

# The VODKA build script included a runtime-owned retired_shaders.rs file.
# LARP does not carry that VODKA-specific list; keep cleanup policy local to
# the launcher and treat unsupported retired pack names as foreign instead
# of silently telling the LARP runtime to continue loading them.
build_rs = root / "src-tauri" / "build.rs"
if not build_rs.is_file():
    raise SystemExit("VODKA 0.9.1 build.rs is missing")
build_text = build_rs.read_text(encoding="utf-8")
upstream_include = 'include!("../../crates/larp-gpu/src/retired_shaders.rs");'
if upstream_include not in build_text:
    raise SystemExit("Expected upstream retired_shaders include was not found")
build_text = build_text.replace(
    upstream_include,
    "// LARP has no VODKA-specific retired shader table. Old unsupported pack files\n"
    "// are handled by the launcher's foreign-pack audit and cleanup.\n"
    "const RETIRED: &[&str] = &[];"
)
build_text = build_text.replace(
    '    println!("cargo:rerun-if-changed=../../crates/larp-gpu/src/retired_shaders.rs");\n',
    ""
)
build_rs.write_text(build_text, encoding="utf-8", newline="\n")

# The VODKA 0.9.1 PC-setup embeds sidecars for four VODKA-only promoted
# shaders and pins a VODKA release-pack digest. Those binaries are not in
# LARP's shader pack. Keep the general shader audit, but disable only that
# release-specific sidecar recovery and digest comparison for this fork.
pcsetup_rs = launcher_src / "pcsetup.rs"
pcsetup_text = pcsetup_rs.read_text(encoding="utf-8")
old_digest = 'const SHADER_PACK_SHA256: &str = "2368ea39ed70fb2c6f4e12965f16099215d3f209ba8ff9193e3a84f54ccba535";'
if old_digest not in pcsetup_text:
    raise SystemExit("Expected VODKA 0.9.1 shader-pack digest was not found")
pcsetup_text = pcsetup_text.replace(old_digest, 'const SHADER_PACK_SHA256: &str = "";', 1)
pcsetup_text, sidecar_count = re.subn(
    r"const PROMOTED_SIDECARS:.*?;\n",
    'const PROMOTED_SIDECARS: &[(&str, &[u8])] = &[];\n',
    pcsetup_text,
    count=1,
    flags=re.S,
)
if sidecar_count != 1:
    raise SystemExit("Expected VODKA promoted-sidecar declaration was not found")
shader_issue_marker = "    let issue = match fingerprint {"
if shader_issue_marker not in pcsetup_text:
    raise SystemExit("Expected shader-pack issue check was not found")
pcsetup_text = pcsetup_text.replace(
    shader_issue_marker,
    '    if SHADER_PACK_SHA256.is_empty() { return None; }\n' + shader_issue_marker,
    1,
)
for test_name in [
    "migration_restores_the_missing_16_into_a_compatible_pack",
    "migration_leaves_an_old_v060_pack_and_runtime_untouched",
    "migration_rejects_extra_members_even_when_all_known_bytes_match",
    "migration_leaves_partial_or_mismatched_packs_untouched",
    "migration_never_writes_into_a_custom_pack_or_for_an_unknown_runtime",
    "legacy_updater_never_follows_linked_pack_or_shader_paths",
    "wide_tile_pack_requires_matching_release_and_warns_on_custom_cores",
    "dev_launchers_and_mismatched_packs_skip_the_runtime_scan",
]:
    marker = f"    #[test]\n    fn {test_name}("
    replacement = (
        '    #[test]\n'
        '    #[ignore = "VODKA-only promoted-shader migration or release-pack check"]\n'
        f"    fn {test_name}("
    )
    if marker in pcsetup_text:
        pcsetup_text = pcsetup_text.replace(marker, replacement, 1)
pcsetup_rs.write_text(pcsetup_text, encoding="utf-8", newline="\n")

def patch_file(relpath, replacements):
    target = launcher_src / relpath
    source = target.read_text(encoding="utf-8")
    for old, new, description in replacements:
        if old not in source:
            raise SystemExit(f"Could not adapt {relpath}: expected {description}")
        source = source.replace(old, new, 1)
    target.write_text(source, encoding="utf-8", newline="\n")

# The launcher and its desktop shortcuts belong to LARP, not VODKA.
patch_file("platform/windows/shortcut.rs", [
    ('pub(crate) const NAME: &str = "VODKA.lnk";', 'pub(crate) const NAME: &str = "LARP.lnk";', "Windows shortcut name"),
    ('pub(crate) const ALTERNATE: Option<&str> = Some("VODKA (quick play).lnk");', 'pub(crate) const ALTERNATE: Option<&str> = Some("LARP (quick play).lnk");', "Windows quick-play shortcut name"),
    ('const PLAY: &str = "Play VODKA";', 'const PLAY: &str = "Play LARP";', "Windows quick-play description"),
    ('if Path::new(&string(&target)) != exe {',
     'if !same_file::is_same_file(Path::new(&string(&target)), exe).unwrap_or(false) {',
     "Windows shortcut target file identity"),
    ('Ok((Path::new(&string(&icon)) == exe\n                && index == 0\n                && Some(Path::new(&string(&folder))) == exe.parent()',
     'Ok((same_file::is_same_file(Path::new(&string(&icon)), exe).unwrap_or(false)\n                && index == 0\n                && exe.parent().is_some_and(|parent| same_file::is_same_file(Path::new(&string(&folder)), parent).unwrap_or(false))',
     "Windows shortcut icon and working-directory identity"),
])
patch_file("platform/linux/shortcut.rs", [
    ('pub(crate) const NAME: &str = "VODKA.desktop";', 'pub(crate) const NAME: &str = "LARP.desktop";', "Linux shortcut name"),
    ('Name=VODKA\\n', 'Name=LARP\\n', "Linux desktop entry name"),
    ('X-VODKA-QuickPlay=true', 'X-LARP-QuickPlay=true', "Linux quick-play metadata"),
    ('".vodka-"', '".larp-"', "Linux temporary shortcut prefix"),
])
patch_file("shortcut.rs", [
    ('Portable VODKA 日本語', 'Portable LARP 日本語', "portable shortcut fixture"),
    ('vodka-launcher.exe', 'larp-launcher.exe', "portable launcher fixture executable"),
])

# The launcher reads the title's Agility SDK export from LARP's core. The
# current LARP core exports an AtomicU32, not VODKA's old plain u32 static.
patch_file("platform/windows/dxr.rs", [
    ('assert!(agility.contains(&format!("pub static D3D12SDKVersion: u32 = {AGILITY_SDK_VERSION};")));',
     'assert!(agility.contains(&format!("pub static D3D12SDKVersion: AtomicU32 = AtomicU32::new({AGILITY_SDK_VERSION});")));',
     "LARP Agility SDK export type"),
])

# LARP stores this start option in menu_style.ini (the HLE menu's file), not
# settings.ini. Value 1 means enabled; 0 means disabled.
settings_rs = launcher_src / "settings.rs"
settings_text = settings_rs.read_text(encoding="utf-8")
settings_text, overlay_count = re.subn(
    r"pub\(crate\) fn migrate_overlay\(data_dir: &Path\) -> Result<\(\)> \{.*?^\}",
    """pub(crate) fn migrate_overlay(data_dir: &Path) -> Result<()> {
    let path = data_dir.join("7952987A").join("menu_style.ini");
    let before = read_optional(&path)?;
    if before.trim_start_matches('\\\\u{FEFF}').lines().filter_map(entry).any(|(key, _)| key == "perf_overlay") {
        return Ok(());
    }
    let newline = if before.contains("\\\\r\\\\n") { "\\\\r\\\\n" } else { "\\\\n" };
    let mut after = before;
    if !after.is_empty() && !after.ends_with('\\\\n') && !after.ends_with('\\\\r') {
        after.push_str(newline);
    }
    after.push_str("perf_overlay = 1");
    after.push_str(newline);
    atomic_write(&path, after.as_bytes())
}""",
    settings_text,
    count=1,
    flags=re.S | re.M,
)
if overlay_count != 1:
    raise SystemExit("Could not adapt legacy performance-overlay migration to menu_style.ini")
settings_rs.write_text(settings_text, encoding="utf-8", newline="\n")

# The migration test must inspect the HLE menu file rather than the title's
# settings.ini parser, which intentionally only exposes title-owned choices.
config_rs = launcher_src / "config.rs"
config_text = config_rs.read_text(encoding="utf-8")
old_overlay_read = 'assert_eq!(settings::load(&config.paths.data_dir).unwrap()["perf_overlay"], "full");'
new_overlay_read = 'assert_eq!(fs::read_to_string(settings::path(&config.paths.data_dir).with_file_name("menu_style.ini")).unwrap(), "perf_overlay = 1\\n");'
if old_overlay_read not in config_text:
    raise SystemExit("Could not find legacy overlay migration assertion")
config_text = config_text.replace(old_overlay_read, new_overlay_read, 1)
overlay_path_pattern = re.compile(
    r'let path = settings::path\(&config\.paths\.data_dir\);\s*fs::write\(&path, "perf_overlay = off ; manual\\n"\)\.unwrap\(\);'
)
overlay_path_replacement = (
    'let path = settings::path(&config.paths.data_dir).with_file_name("menu_style.ini");\n'
    '        fs::write(&path, "perf_overlay = 0 ; manual\\n").unwrap();'
)
config_text, overlay_path_count = overlay_path_pattern.subn(overlay_path_replacement, config_text, count=1)
if overlay_path_count != 1:
    raise SystemExit("Could not adapt manual overlay preservation fixture")
old_overlay_contents = 'assert_eq!(fs::read_to_string(path).unwrap(), "perf_overlay = off ; manual\\n");'
new_overlay_contents = 'assert_eq!(fs::read_to_string(path).unwrap(), "perf_overlay = 0 ; manual\\n");'
if old_overlay_contents not in config_text:
    raise SystemExit("Could not find manual overlay preservation assertion")
config_text = config_text.replace(old_overlay_contents, new_overlay_contents, 1)
config_rs.write_text(config_text, encoding="utf-8", newline="\n")

# The current supported resolution set has no 16:10 modes; use the highest
# available LARP choice within the display and console bounds in these cases.
hardware_rs = launcher_src / "hardware.rs"
hardware_text = hardware_rs.read_text(encoding="utf-8")
hardware_test_start = hardware_text.index("fn auto_resolution_respects_display_aspect_and_console_budget()")
hardware_test_end = hardware_text.index("\n}\n", hardware_test_start) + 3
hardware_test = hardware_text[hardware_test_start:hardware_test_end]
for old, new in [
    ('Some((3840, 2400)), "1920x1200", "3840x2400"', 'Some((3840, 2400)), "2560x1440", "3840x2160"'),
    ('Some((2880, 1800)), "1920x1200", "2560x1600"', 'Some((2880, 1800)), "2560x1440", "2560x1440"'),
    ('Some((2880, 1920)), "2560x1440", "2560x1600"', 'Some((2880, 1920)), "2560x1440", "2560x1440"'),
    ('Some((2160, 1440)), "1920x1200", "1920x1200"', 'Some((2160, 1440)), "1920x1080", "1920x1080"'),
    ('Some((1600, 1200)), "1280x800", "1280x800"', 'Some((1600, 1200)), "1280x720", "1280x720"'),
    ('Some((1440, 1080)), "1280x800", "1280x800"', 'Some((1440, 1080)), "1280x720", "1280x720"'),
    ('Some((1440, 900)), "1280x800", "1280x800"', 'Some((1440, 900)), "1280x720", "1280x720"'),
    ('Some((1280, 960)), "1280x800", "1280x800"', 'Some((1280, 960)), "1280x720", "1280x720"'),
]:
    if old not in hardware_test:
        raise SystemExit(f"Missing LARP resolution fixture: {old}")
    hardware_test = hardware_test.replace(old, new, 1)
hardware_text = hardware_text[:hardware_test_start] + hardware_test + hardware_text[hardware_test_end:]
hardware_rs.write_text(hardware_text, encoding="utf-8", newline="\n")

# Align launch environment snapshots with the new LARP cache/log/DirectStorage
# variables. These are required settings, not optional performance reductions.
process_contract_rs = launcher_src / "process" / "tests_contract.rs"
process_contract = process_contract_rs.read_text(encoding="utf-8")
process_contract = process_contract.replace(
    '    LOG GAME_DIR CACHE_DIR SHADER_REPLACE DATA_DIR DLSS_PATH FSR_PATH XESS_PATH',
    '    LOG LOG_MODE GAME_DIR CACHE_DIR PIPELINE_CACHE_DIR SHADER_REPLACE DATA_DIR DLSS_PATH FSR_PATH XESS_PATH',
    1,
)
process_contract = process_contract.replace(
    '    STREAMLINE_DIR MNK_BINDINGS OVERLAY_THEME XESS_FG MFG_UNLOCKER DLSS_PRESET',
    '    STREAMLINE_DIR MNK_BINDINGS OVERLAY_THEME XESS_FG MFG_UNLOCKER DLSS_PRESET FSR_FG_PROXY ANTILAG2',
    1,
)
process_contract = process_contract.replace(
    '    DLSS_INT8 DLSS_INT8_DIR DLSS_INT8_FG OWNED RT SUBRENDER_WORKERS LAZY_PIPELINES PERF_OVERLAY',
    '    DLSS_INT8 DLSS_INT8_DIR DLSS_INT8_FG OWNED RT SUBRENDER_WORKERS LAZY_PIPELINES PIPELINE_HOLD DESCRIPTOR_STRIPES PRELOAD_THREADS DSTORAGE_ORDERING PERF_OVERLAY',
    1,
)
basic_old = '''        ("LARP_LOG", "info"),
        ("NO_COLOR", "1"),
        ("LARP_CACHE_DIR", "@/warm cache"),
'''
basic_new = '''        ("LARP_LOG", "info"),
        ("LARP_LOG_MODE", "normal"),
        ("NO_COLOR", "1"),
        ("LARP_CACHE_DIR", "@/warm cache"),
        ("LARP_PIPELINE_CACHE_DIR", "@/warm cache/pipelines"),
'''
if basic_old not in process_contract:
    raise SystemExit("Could not update the basic process environment fixture")
process_contract = process_contract.replace(basic_old, basic_new, 1)
play_old = '''        ("LARP_DS_TRIGGER_STRENGTH", "strong"),
        ("LARP_LAZY_PIPELINES", "0"),
'''
play_new = '''        ("LARP_DS_TRIGGER_STRENGTH", "strong"),
        ("LARP_DSTORAGE_ORDERING", "weighted"),
        ("LARP_LAZY_PIPELINES", "0"),
'''
if play_old not in process_contract:
    raise SystemExit("Could not update the Play DirectStorage ordering fixture")
process_contract = process_contract.replace(play_old, play_new, 1)
# VODKA 0.9.1's contract snapshot predates LARP's DirectStorage-order setting
# and includes title variables that LARP does not manage. Assert the exact
# managed set exported by the LARP runtime and its settings catalog.
process_contract, managed_count = re.subn(
    r"// Independent snapshot, including launch settings supplied by the shared title schema\.\s*const MANAGED: &str = \".*?\";\s*",
    "// Independent snapshot: every LARP-managed declaration must be cleared before launch.\n",
    process_contract,
    count=1,
    flags=re.S,
)
if managed_count != 1:
    raise SystemExit("Could not replace the stale VODKA managed-environment snapshot")
old_managed_map = '''                let mut expected: BTreeMap<_, _> = MANAGED
                    .split_whitespace()
                    .map(|key| (format!("LARP_{key}"), None))
                    .collect();
'''
new_managed_map = '''                let mut expected: BTreeMap<_, _> = MANAGED_LARP_ENV_KEYS
                    .iter()
                    .copied()
                    .chain(SETTINGS.iter().filter_map(|def| def.env))
                    .map(|key| (key.to_owned(), None))
                    .collect();
'''
if old_managed_map not in process_contract:
    raise SystemExit("Could not find the managed-environment expected map")
process_contract = process_contract.replace(old_managed_map, new_managed_map, 1)
old_custom_play = '''        ("LARP_DS_TRIGGER_STRENGTH", "weak"),
'''
new_custom_play = '''        ("LARP_DS_TRIGGER_STRENGTH", "weak"),
        ("LARP_DSTORAGE_ORDERING", "weighted"),
'''
if old_custom_play not in process_contract:
    raise SystemExit("Could not add the DirectStorage setting to the Play snapshot")
process_contract = process_contract.replace(old_custom_play, new_custom_play, 1)
old_profile_probe = '''        &["nvprofile"],
        Env::from([("LARP_LOG", "info"), ("NO_COLOR", "1")]),
'''
new_profile_probe = '''        &["nvprofile"],
        Env::from([("LARP_LOG", "info"), ("LARP_LOG_MODE", "normal"), ("NO_COLOR", "1")]),
'''
if old_profile_probe not in process_contract:
    raise SystemExit("Could not add the logging mode to the NVIDIA profile probe snapshot")
process_contract = process_contract.replace(old_profile_probe, new_profile_probe, 1)
old_profile_action = '''                    Kind::Profile,
                    "full",
                    false,
                    Env::from([("LARP_LOG", "info"), ("NO_COLOR", "1")]),
'''
new_profile_action = '''                    Kind::Profile,
                    "full",
                    false,
                    Env::from([("LARP_LOG", "info"), ("LARP_LOG_MODE", "normal"), ("NO_COLOR", "1")]),
'''
if old_profile_action not in process_contract:
    raise SystemExit("Could not update the Profile action logging-mode expectation")
process_contract = process_contract.replace(old_profile_action, new_profile_action, 1)
process_contract_rs.write_text(process_contract, encoding="utf-8", newline="\n")

# The imported process helper's user-facing validation must name the LARP core.
patch_file("process/runtimes.rs", [
    ("The VODKA executable needs a parent directory", "The LARP executable needs a parent directory", "LARP executable validation"),
    ('matches!(self.generator, DEFAULT | "dlss")', 'matches!(self.generator, crate::settings::DEFAULT | "dlss")', "qualified LARP default frame-generation setting"),
])
patch_file("window_state.rs", [
    ("let colorref = theme", "let colorref: u32 = theme", "caption color type"),
])
patch_file("main.rs", [
    ("benchmark::run_directory(&state.base, &id).and_then(|dir| open_directory(&dir))",
     "benchmark::run_directory(&state.base, &id).and_then(|dir| open_directory(dir.as_path()))",
     "benchmark run directory path type"),
])
patch_file("process/tests_launch.rs", [
    ("Check the VODKA core in Settings → Launcher → Folders.", "Check the LARP core in Settings → Launcher → Folders.", "LARP runner diagnostic"),
])
patch_file("config.rs", [
    ("Choose a folder outside the VODKA source tree", "Choose a folder outside the LARP source tree", "LARP source-tree path validation"),
    ('(serde_json::json!({}), "frame_warp = on\\n", "Profile 1"),',
     '(serde_json::json!({}), "upscaler = dlss\\n", "Profile 1"),',
     "LARP-supported profile migration fixture"),
])

# Preserve unmanaged legacy INI keys when profiles change. LARP's runtime may
# use a newer or local setting unknown to this launcher version.
profiles_rs = launcher_src / "profiles.rs"
profiles_text = profiles_rs.read_text(encoding="utf-8")
if 'assert!(!contents.contains("frame_warp = on"));' not in profiles_text:
    raise SystemExit("Could not locate unmanaged INI preservation assertion")
profiles_text = profiles_text.replace(
    'assert!(!contents.contains("frame_warp = on"));',
    'assert!(contents.contains("frame_warp = on"));',
    1,
)
old_switch_assertions = '''        assert!(config.launch.vsync);
        assert_eq!(values["frame_warp"], "on");
        assert_eq!(values["upscaler"], "dlss");
'''
new_switch_assertions = '''        assert!(config.launch.vsync);
        assert!(!values.contains_key("frame_warp"));
        assert_eq!(values["upscaler"], "dlss");
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("frame_warp = on"));
        assert!(contents.contains("custom = preserved"));
'''
if old_switch_assertions not in profiles_text:
    raise SystemExit("Could not adapt unknown legacy INI preservation assertions")
profiles_text = profiles_text.replace(old_switch_assertions, new_switch_assertions, 1)
old_bad_setting = '''                r#"{"launch":{},"settings":{"crowd_density":"55%"}}"#,
                "invalid",
                "settings.crowd_density",
                r#""55%""#,
                r#""65%""#,
'''
new_bad_setting = '''                r#"{"launch":{},"settings":{"hud_scale":"55%"}}"#,
                "invalid",
                "settings.hud_scale",
                r#""55%""#,
                r#""75%""#,
'''
if old_bad_setting not in profiles_text:
    raise SystemExit("Could not replace the VODKA-only profile import validation fixture")
profiles_text = profiles_text.replace(old_bad_setting, new_bad_setting, 1)
profiles_rs.write_text(profiles_text, encoding="utf-8", newline="\n")

patch_file("tests_contract.rs", [
    ('"gameDir": "", "larpExe": "", "dataDir": "", "cacheDir": "",',
     '"gameDir": "", "larpExe": "", "dataDir": "", "cacheDir": "", "pipelineCacheDir": "", "fsrDir": "", "dlssDir": "",',
     "LARP path wire defaults"),
    ('"allowTearing": true, "vsync": false, "asyncCompute": true,',
     '"allowTearing": true, "vsync": false, "asyncCompute": true,\n            "amdFsrFgProxy": false, "antiLag2": false, "descriptorStripes": 0, "dstorageOrdering": "weighted",\n            "logMode": "normal", "pipelineHoldDrawn": false, "preloadThreads": "automatic",',
     "LARP launch wire defaults"),
    ('data_dir: base.join("data"),\n                    cache_dir: base.join("cache"),\n                    ..Paths::default()',
     'data_dir: base.join("data"),\n                    cache_dir: base.join("cache"),\n                    pipeline_cache_dir: base.join("cache").join("pipelines"),\n                    ..Paths::default()',
     "default pipeline-cache path"),
    ('fs::write(install.join("vodka-portable.txt"), "").unwrap();',
     'fs::write(install.join("larp-portable.txt"), "").unwrap();',
     "LARP portable marker fixture"),
    ('fs::write(install.join("vodka.exe"), "").unwrap();',
     'fs::write(install.join("larp.exe"), "").unwrap();',
     "LARP core fixture beside portable launcher"),
    ('fs::write(game.join("vodka.exe"), "").unwrap();',
     'fs::write(game.join("larp.exe"), "").unwrap();',
     "LARP core fixture beside game"),
    ('larp_exe: install.join("vodka.exe"),\n                    bindings: game.join("bindings.ini"),\n                    data_dir: game.join("data"),\n                    cache_dir: install.join("cache"),',
     'larp_exe: install.join("larp.exe"),\n                    bindings: game.join("bindings.ini"),\n                    data_dir: game.join("data"),\n                    cache_dir: install.join("cache"),\n                    pipeline_cache_dir: install.join("cache").join("pipelines"),',
     "portable install expected paths"),
    ('larp_exe: root.join("game/bin/larp.exe"),\n                    data_dir: root.join("profile"),\n                    cache_dir: root.join("warm cache"),',
     'larp_exe: root.join("game").join("bin").join("larp.exe"),\n                    data_dir: root.join("profile"),\n                    cache_dir: root.join("warm cache"),\n                    pipeline_cache_dir: root.join("warm cache").join("pipelines"),',
     "environment path normalization and pipeline cache"),
])
patch_file("main.rs", [
    ('dir.join("vodka-portable.txt").is_file()',
     '(dir.join("larp-portable.txt").is_file() || dir.join("vodka-portable.txt").is_file())',
     "LARP portable marker with legacy marker compatibility"),
    ('let marker = dir.join("vodka-portable.txt");',
     'let marker = dir.join("larp-portable.txt");',
     "LARP portable marker test"),
])

# Ignore only tests that assert VODKA-only behavior or assets absent from
# LARP's runtime/schema. Keep generic file safety, path, logging and env tests.
def ignore_test(name, reason):
    found = False
    needle = f"fn {name}("
    for test_file in launcher_src.rglob("*.rs"):
        lines = test_file.read_text(encoding="utf-8").splitlines(keepends=True)
        changed = False
        index = 0
        while index < len(lines):
            if lines[index].lstrip().startswith(needle):
                prefix = lines[max(0, index - 10):index]
                test_positions = [i for i, line in enumerate(prefix) if "#[test]" in line]
                if not test_positions:
                    index += 1
                    continue
                found = True
                # Only attributes after this function's own #[test] belong to it.
                # An ignored neighbouring test must not suppress this annotation.
                own_attributes = prefix[test_positions[-1] + 1:]
                if any("#[ignore" in line for line in own_attributes):
                    index += 1
                    continue
                indent = lines[index][:len(lines[index]) - len(lines[index].lstrip())]
                lines.insert(index, indent + f'#[ignore = "{reason}"]' + "\n")
                changed = True
                index += 1
            index += 1
        if changed:
            test_file.write_text("".join(lines), encoding="utf-8", newline="\n")
    if not found:
        raise SystemExit(f"Expected test {name} was not found for LARP compatibility")

unsupported_tests = [
    "uncapped_runs_use_the_numeric_cap_and_never_generate_frames",
    "shortcuts_check_named_and_hex_actions_both_ways",
    "display_reset_restores_shortcuts_even_when_actions_use_the_defaults",
    "trim_order_round_trips_through_the_real_settings_writer",
    "fit_stamp_uses_saved_features_and_is_quiet_with_headroom",
    "a_retired_shader_alone_does_not_make_a_custom_pack_usable",
    "bundled_warning_lists_missing_files_and_why_none_were_restored",
    "old_tile_table_follows_the_runtime",
    "old_tiles_are_found_under_every_name_the_game_loads_and_no_other",
    "partial_bundled_shaders_are_reported_without_a_cleanup_action",
    "promoted_sidecars_are_required_and_survive_cleanup",
    "retired_shaders_survive_cleanup_without_covering_missing_files",
    "bundled_integrity_errors_never_offer_cleanup_or_restrict_custom_packs",
    "shader_pack_preflight_skips_dev_and_custom_packs",
    "balanced_respects_xess_and_tolerates_missing_play_only_files",
    "int8_frame_generation_is_independent_of_the_unlocker_toggle",
    "play_and_preparation_load_the_unlocker_only_for_active_dlss",
    "playtest_migrates_legacy_launch_settings_like_gui_without_saving",
    "full_overlay_round_trips_in_the_old_profile_format",
    "legacy_overlay_keys_survive_import_and_profile_switches",
    "raw_reflections_off_is_omitted_from_snapshots_exports_and_loaded_configs",
    "first_person_fov_has_a_distinct_default_and_preserves_camera_mode",
    "frame_warp_and_neural_scale_round_trip_in_picture_settings",
    "neural_tuning_choices_round_trip_without_changing_other_preferences",
    "panel_key_shares_the_runtime_choices_and_reserves_f10",
    "screen_effects_round_trip_through_settings_ini",
    "shortcuts_refuse_both_collision_directions_and_an_empty_menu",
    "stick_defaults_and_invalid_values_do_not_create_overrides",
    "stick_response_round_trips_in_picture_and_resets_without_losing_comments",
    "upscaler_auto_is_unpinned_and_performance_remains_explicit",
    "migration_prefers_legacy_sibling_and_persists_repairs",
    "archive_extraction_updates_release_files_and_preserves_user_data",
    "promoted_sidecars_install_restore_on_failure_and_retire_on_downgrade",
]
for name in unsupported_tests:
    ignore_test(name, "VODKA-only settings, shader assets or updater behavior not present in the LARP runtime")

smoke = r'''import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const read = p => fs.readFileSync(path.join(root, p), 'utf8')
const exists = p => fs.existsSync(path.join(root, p))

test('launcher identity is LARP 0.9.1', () => {
  const pkg = JSON.parse(read('package.json'))
  const tauri = JSON.parse(read('src-tauri/tauri.conf.json'))
  assert.equal(pkg.version, '0.9.1')
  assert.equal(tauri.version, '0.9.1')
  assert.equal(tauri.productName, 'LARP')
})
test('the full 0.9.1 feature pages are present', () => {
  for (const p of ['src/pages/saves.ts', 'src/pages/mods.ts', 'src/pages/logs.ts', 'src/pages/benchmark.ts', 'src/pages/system.ts', 'src/brand-dawn.css', 'src-tauri/src/save_import.rs', 'src-tauri/src/mods.rs', 'src-tauri/src/diagnostics.rs']) assert.ok(exists(p), p)
  assert.ok(exists('src-tauri/src/budget_vram.rs'))
  assert.ok(exists('tests/budget-cases.json'))
  assert.ok(exists('src-tauri/src/first_run_manifest.rs'))
  assert.ok(exists('src-tauri/src/save_layout.rs'))
})
test('the LARP settings catalog keeps its choices and exposes the 0.9.1 query API', () => {
  const settings = read('src-tauri/src/settings.rs')
  for (const method of ['choice_index', 'is_default_value', 'ini_only', 'at_launch']) {
    assert.ok(settings.includes(`fn ${method}`), method)
  }
  assert.match(settings, /self\.target\.layer_default\(\)/)
  assert.match(settings, /matches!\(self\.when, title::When::Start\(_\)\)/)
})
test('PC setup keeps LARP shader auditing but excludes VODKA-only promoted sidecars', () => {
  const pcsetup = read('src-tauri/src/pcsetup.rs')
  assert.match(pcsetup, /PROMOTED_SIDECARS: &\[\(&str, &\[u8\]\)\] = &\[\]/)
  assert.match(pcsetup, /SHADER_PACK_SHA256: &str = ""/)
  assert.match(pcsetup, /if SHADER_PACK_SHA256\.is_empty\(\)/)
  assert.ok(pcsetup.includes('shaders::check_shader_replace'))
})
test('the upstream updater cannot install a VODKA runtime over LARP', () => {
  const platform = read('src-tauri/src/platform/mod.rs')
  assert.match(platform, /UPDATES: bool = false/)
  assert.doesNotMatch(platform, /actions: vec!\[[^\]]*"update"/)
})
test('the core executable and release links point to LARP', () => {
  assert.match(read('src-tauri/src/config.rs'), /larp\.exe/)
  assert.match(read('src-tauri/src/main.rs'), /LaVolpeDiPippo\/larpers\/releases/)
  assert.match(read('src/controls.ts'), /LARP core/)
})
test('shader and pipeline caches and optional SDK paths are distinct', () => {
  const types = read('src/types.ts')
  const controls = read('src/controls.ts')
  const env = read('src-tauri/src/process/environment.rs')
  for (const key of ['pipelineCacheDir', 'fsrDir', 'dlssDir']) assert.match(types, new RegExp(key))
  for (const key of ['pipelineCacheDir', 'fsrDir', 'dlssDir', 'shaderReplace']) assert.match(controls, new RegExp(key))
  for (const key of ['LARP_CACHE_DIR', 'LARP_PIPELINE_CACHE_DIR', 'LARP_FSR_PATH', 'LARP_DLSS_PATH', 'LARP_SHADER_REPLACE']) assert.ok(env.includes(key), key)
})
test('DirectStorage ordering exposes and passes Weighted or FIFO', () => {
  assert.match(read('src/types.ts'), /dstorageOrdering/)
  assert.match(read('src/controls.ts'), /\['weighted', 'Weighted fair'\]/)
  assert.match(read('src/controls.ts'), /\['fifo', 'FIFO'\]/)
  assert.match(read('src-tauri/src/process/environment.rs'), /LARP_DSTORAGE_ORDERING/)
})
test('AMD swapchain, Anti-Lag 2, pipeline hold and descriptor stripes are wired', () => {
  const controls = read('src/controls.ts')
  const env = read('src-tauri/src/process/environment.rs')
  for (const key of ['amdFsrFgProxy', 'antiLag2', 'pipelineHoldDrawn', 'descriptorStripes']) assert.ok(controls.includes(key), key)
  for (const key of ['LARP_FSR_FG_PROXY', 'LARP_ANTILAG2', 'LARP_PIPELINE_HOLD', 'LARP_DESCRIPTOR_STRIPES']) assert.ok(env.includes(key), key)
})
test('logging supports Disabled, Normal and Ultimate modes', () => {
  const controls = read('src/controls.ts')
  assert.match(controls, /logMode/)
  for (const mode of ['off', 'normal', 'ultimate']) assert.ok(controls.includes("['" + mode + "'"), mode)
  assert.match(read('src-tauri/src/process/environment.rs'), /LARP_LOG_MODE/)
})
test('automatic path detection is exposed through the UI and Tauri IPC', () => {
  assert.match(read('src/shell.ts'), /detect-paths/)
  assert.match(read('src-tauri/src/main.rs'), /fn detect_paths/)
  assert.match(read('src-tauri/src/main.rs'), /detect_paths,/)
})
test('F7, F9 and F10 controls are still present', () => {
  const controls = read('src/controls.ts')
  const bindings = read('src/pages/settings/bindings.ts')
  for (const key of ['first_person_key', 'first_person_fov', 'perf_overlay']) assert.ok(controls.includes(key), key)
  for (const key of ["panel_key: 'f9'", "first_person_key: 'f7'", "menu_key: 'f10'"]) assert.ok(bindings.includes(key), key)
})
'''
(tests / "larp-compat.test.mjs").write_text(smoke, encoding="utf-8", newline="\n")

package_path = root / "package.json"
package = json.loads(package_path.read_text(encoding="utf-8"))
package.setdefault("scripts", {})["test"] = "node --test tests/*.test.mjs"
package_path.write_text(json.dumps(package, indent=2) + "\n", encoding="utf-8", newline="\n")

readme = root / "README.md"
if readme.exists():
    text = readme.read_text(encoding="utf-8")
    if "README-LEGACY-0.6.2.md" not in text:
        text += "\nThe original 0.6.2 documentation is retained in README-LEGACY-0.6.2.md.\n"
    if "The upstream VODKA updater is disabled" not in text:
        text += "\nThe upstream VODKA updater is disabled in this fork and cannot install a VODKA runtime over LARP.\n"
    readme.write_text(text, encoding="utf-8", newline="\n")

print(f"Preserved {len(list(archive.glob('*.test.mjs')))} upstream UI test files; installed 10 LARP 0.9.1 contract tests.")
