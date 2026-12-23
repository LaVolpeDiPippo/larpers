import test from 'node:test'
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
