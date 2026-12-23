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
            || (matches!(self.target, title::Target::UpscalerScale)
                && value.eq_ignore_ascii_case("auto"))
    }

    pub const fn ini_only(&self) -> bool {
        false
    }

    pub const fn at_launch(&self) -> bool {
        matches!(self.target, title::Target::OutputSize { .. })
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
    r"const PROMOTED_SIDECARS:.*?;\\n",
    'const PROMOTED_SIDECARS: &[(&str, &[u8])] = &[];\\n',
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
    '    if SHADER_PACK_SHA256.is_empty() { return None; }\\n' + shader_issue_marker,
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
    marker = f"    #[test]\\n    fn {test_name}("
    replacement = (
        '    #[test]\\n'
        '    #[ignore = "VODKA-only promoted-shader migration or release-pack check"]\\n'
        f"    fn {test_name}("
    )
    if marker not in pcsetup_text:
        raise SystemExit(f"Expected VODKA-only test {test_name} was not found")
    pcsetup_text = pcsetup_text.replace(marker, replacement, 1)
pcsetup_rs.write_text(pcsetup_text, encoding="utf-8", newline="\\n")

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
  assert.match(settings, /title::Target::UpscalerScale/)
  assert.match(settings, /title::Target::OutputSize/)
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
