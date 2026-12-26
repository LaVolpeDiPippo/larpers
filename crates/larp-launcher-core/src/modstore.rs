//! Safe community mod catalogue, GitHub Release downloads and ZIP installation.
//!
//! Downloaded packages are treated as untrusted data. The installer never runs
//! package executables or scripts, refuses path traversal and proxy DLL names,
//! and installs each package into its own directory.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::{Client, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

pub const CATALOG_URL: &str = "https://portwatch-vi.xyz/data/mods.json";
pub const TRACKER_URL: &str = "https://portwatch-vi.xyz/data/tracker.json";
const SDL3_URL: &str = "https://github.com/libsdl-org/SDL/releases/download/release-3.4.22/SDL3-3.4.22-win32-x64.zip";
const SDL3_SHA256: &str = "274a51d063f1e66dc4a529af80e52e5f9de382be3f045b84f0560d76b277f417";

const MAX_DOWNLOAD_BYTES: u64 = 200 * 1024 * 1024;
const MAX_ARCHIVE_FILES: usize = 2_000;
const MAX_EXTRACTED_BYTES: u64 = 500 * 1024 * 1024;
const MAX_SINGLE_FILE_BYTES: u64 = 200 * 1024 * 1024;

const BLOCKED_DLL_NAMES: &[&str] = &[
    "winmm.dll", "version.dll", "dinput8.dll", "dxgi.dll", "d3d12.dll",
    "d3d11.dll", "d3d9.dll", "ddraw.dll", "dsound.dll", "opengl32.dll",
    "xinput1_1.dll", "xinput1_2.dll", "xinput1_3.dll", "xinput1_4.dll",
    "xinput9_1_0.dll", "sdl3.dll",
];
const BLOCKED_EXTENSIONS: &[&str] = &[
    "exe", "com", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js",
    "msi", "scr", "lnk", "reg", "hta", "jar", "py", "psd1",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogMod {
    pub id: String,
    pub name: String,
    pub repo: String,
    pub category: String,
    pub description: String,
    pub licence: String,
    pub latest_tag: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub name: String,
    pub directory: PathBuf,
    pub plugin_files: usize,
    pub data_files: usize,
    pub checksum_verified: bool,
}

/// One managed package in the launcher's dedicated mod directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledPackage {
    pub name: String,
    pub directory: PathBuf,
    pub source: String,
    pub checksum_verified: bool,
    pub plugin_files: usize,
    pub enabled_files: usize,
}

#[derive(Clone, Debug)]
struct ReleaseAsset {
    name: String,
    url: String,
    size: u64,
    sha256: Option<String>,
}

fn client() -> Result<Client> {
    Client::builder()
        .user_agent("LARP-Launcher/0.1.0")
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(90))
        .build()
        .context("creating the HTTPS client")
}

fn response_bytes(response: Response, max_bytes: u64) -> Result<Vec<u8>> {
    let response = response.error_for_status().context("HTTP request failed")?;
    if let Some(size) = response.content_length() {
        ensure!(size <= max_bytes, "download too large ({size} bytes; limit {max_bytes})");
    }
    let mut limited = response.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    limited.read_to_end(&mut bytes).context("reading download")?;
    ensure!(bytes.len() as u64 <= max_bytes, "download exceeds the {max_bytes}-byte limit");
    Ok(bytes)
}

fn get_json(client: &Client, url: &str) -> Result<Value> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .with_context(|| format!("requesting {url}"))?;
    let bytes = response_bytes(response, 12 * 1024 * 1024)?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing JSON from {url}"))
}

fn is_valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else { return false };
    let Some(name) = parts.next() else { return false };
    parts.next().is_none()
        && !owner.is_empty()
        && !name.is_empty()
        && repo.len() <= 160
        && repo.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
        && !repo.contains("..")
}

pub fn parse_github_repository(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let repo = if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest.trim_end_matches('/').strip_suffix(".git").unwrap_or(rest.trim_end_matches('/'))
    } else {
        trimmed.strip_suffix(".git").unwrap_or(trimmed)
    };
    ensure!(is_valid_repo(repo), "inserisci un repository GitHub nel formato https://github.com/utente/repository");
    Ok(repo.to_ascii_lowercase())
}

fn flagged_repositories(tracker: &Value) -> HashSet<String> {
    tracker
        .get("flagged")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|group| group.get("members").and_then(Value::as_array).into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_ascii_lowercase)
        .collect()
}

pub fn parse_catalogue(catalogue: &Value, tracker: &Value) -> Vec<CatalogMod> {
    let flagged = flagged_repositories(tracker);
    let mut entries = Vec::new();
    let Some(mods) = catalogue.get("mods").and_then(Value::as_array) else {
        return entries;
    };

    for item in mods {
        let Some(id) = item.get("id").and_then(Value::as_str) else { continue };
        let Some(repo) = item.get("repo").and_then(Value::as_str) else { continue };
        let Some(repo) = repo.strip_suffix(".git").or(Some(repo)) else { continue };
        let gh = &item["gh"];
        let category = item.get("category").and_then(Value::as_str).unwrap_or("").to_owned();
        if !is_valid_repo(repo)
            || item.get("forge").and_then(Value::as_bool).unwrap_or(false)
            || item.get("hidden").and_then(Value::as_bool).unwrap_or(false)
            || gh.get("archived").and_then(Value::as_bool).unwrap_or(false)
            || category.eq_ignore_ascii_case("launchers")
            || flagged.contains(&repo.to_ascii_lowercase())
        {
            continue;
        }
        let release_tag = gh
            .get("release")
            .and_then(|v| v.get("tag"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        entries.push(CatalogMod {
            id: id.to_owned(),
            name: item.get("name").and_then(Value::as_str).unwrap_or(id).to_owned(),
            repo: repo.to_ascii_lowercase(),
            category,
            description: gh
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| gh.get("lead").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned(),
            licence: gh.get("licence").and_then(Value::as_str).unwrap_or("").to_owned(),
            latest_tag: release_tag,
        });
    }

    entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    entries
}

pub fn fetch_catalogue() -> Result<Vec<CatalogMod>> {
    let http = client()?;
    let catalogue = get_json(&http, CATALOG_URL).context("downloading the community mod catalogue")?;
    // Fail closed: without the tracker we cannot hide repositories currently flagged by it.
    let tracker = get_json(&http, TRACKER_URL).context("downloading the catalogue safety tracker")?;
    let entries = parse_catalogue(&catalogue, &tracker);
    ensure!(!entries.is_empty(), "the catalogue did not return any installable GitHub mods");
    Ok(entries)
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(ch.to_ascii_lowercase());
            separator = false;
        } else {
            separator = true;
        }
        if slug.len() >= 56 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() { "community-mod".to_owned() } else { slug }
}

fn release_assets(http: &Client, repo: &str) -> Result<Vec<ReleaseAsset>> {
    ensure!(is_valid_repo(repo), "repository GitHub non valido");
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let value = get_json(http, &url).with_context(|| format!("reading latest release of {repo}"))?;
    let owner = repo.to_ascii_lowercase();
    let Some(assets) = value.get("assets").and_then(Value::as_array) else {
        bail!("il repository {repo} non pubblica asset nella release più recente");
    };
    let mut out = Vec::new();
    for asset in assets {
        let (Some(name), Some(url)) = (
            asset.get("name").and_then(Value::as_str),
            asset.get("browser_download_url").and_then(Value::as_str),
        ) else { continue };
        let expected_prefix = format!("https://github.com/{owner}/releases/download/");
        if !url.to_ascii_lowercase().starts_with(&expected_prefix) {
            continue;
        }
        let digest = asset
            .get("digest")
            .and_then(Value::as_str)
            .and_then(|value| value.strip_prefix("sha256:"))
            .filter(|value| value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_ascii_lowercase);
        out.push(ReleaseAsset {
            name: name.to_owned(),
            url: url.to_owned(),
            size: asset.get("size").and_then(Value::as_u64).unwrap_or(0),
            sha256: digest,
        });
    }
    Ok(out)
}

fn choose_asset(assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
    let ext = |name: &str| Path::new(name).extension().and_then(|v| v.to_str()).unwrap_or("").to_ascii_lowercase();
    assets.iter().find(|asset| ext(&asset.name) == "zip")
        .or_else(|| assets.iter().find(|asset| matches!(ext(&asset.name).as_str(), "dll" | "asi")))
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn install_github_mod(repository: &str, display_name: Option<&str>, mods_directory: &Path, allow_unverified: bool) -> Result<InstallReport> {
    let repo = parse_github_repository(repository)?;
    let http = client()?;
    let assets = release_assets(&http, &repo)?;
    let asset = choose_asset(&assets).with_context(|| {
        format!("nessun archivio ZIP, file DLL o ASI trovato nella release più recente di {repo}")
    })?;
    ensure!(
        asset.size == 0 || asset.size <= MAX_DOWNLOAD_BYTES,
        "l'asset della mod supera il limite di {} MiB",
        MAX_DOWNLOAD_BYTES / (1024 * 1024)
    );
    let checksum_verified = asset.sha256.is_some();
    if !checksum_verified && !allow_unverified {
        bail!("la release non pubblica un digest SHA-256. Attiva il consenso per installare codice community non verificato.");
    }
    let response = http.get(&asset.url).send().context("scaricando l'asset della release GitHub")?;
    let bytes = response_bytes(response, MAX_DOWNLOAD_BYTES)?;
    if let Some(expected) = &asset.sha256 {
        let actual = sha256(&bytes);
        ensure!(actual.eq_ignore_ascii_case(expected), "SHA-256 dell'asset non corrispondente: download rifiutato");
    }
    let default_name = repo.rsplit('/').next().unwrap_or("community-mod");
    let name = display_name.unwrap_or(default_name);
    let slug = slugify(default_name);
    install_payload(&bytes, &asset.name, &slug, name, &repo, mods_directory, checksum_verified)
}

pub fn install_zip_file(zip_path: &Path, mods_directory: &Path, allow_unverified: bool) -> Result<InstallReport> {
    ensure!(allow_unverified, "un archivio ZIP locale non ha una firma verificata: conferma prima l'installazione di codice community");
    let metadata = fs::metadata(zip_path).with_context(|| format!("reading {}", zip_path.display()))?;
    ensure!(metadata.is_file(), "il percorso selezionato non è un file");
    ensure!(metadata.len() <= MAX_DOWNLOAD_BYTES, "l'archivio supera il limite di 200 MiB");
    let bytes = fs::read(zip_path).with_context(|| format!("reading {}", zip_path.display()))?;
    let label = zip_path.file_stem().and_then(|s| s.to_str()).unwrap_or("imported-mod");
    let slug = slugify(label);
    install_payload(&bytes, "import.zip", &slug, label, "file locale", mods_directory, false)
}

fn safe_relative_path(raw: &str) -> Result<PathBuf> {
    let normalized = raw.replace('\\', "/");
    ensure!(!normalized.is_empty(), "ZIP contiene un percorso vuoto");
    ensure!(!normalized.starts_with('/') && !normalized.starts_with("//"), "ZIP contiene un percorso assoluto");
    ensure!(!normalized.contains('\0'), "ZIP contiene un percorso non valido");
    let mut path = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() {
            continue;
        }
        ensure!(part != "." && part != "..", "ZIP contiene path traversal");
        ensure!(!part.contains(':') && !part.contains('<') && !part.contains('>') && !part.contains('|') && !part.contains('*') && !part.contains('?') && !part.contains('"'), "ZIP contiene un nome non valido per Windows");
        let stem = part.split('.').next().unwrap_or(part).trim_end_matches([' ', '.']).to_ascii_uppercase();
        ensure!(!matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"), "ZIP contiene un nome riservato da Windows");
        path.push(part);
    }
    ensure!(!path.as_os_str().is_empty(), "ZIP contiene un percorso non valido");
    Ok(path)
}

fn is_blocked_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    BLOCKED_EXTENSIONS.contains(&ext.as_str())
        || BLOCKED_DLL_NAMES.contains(&name.as_str())
        || name.starts_with("xinput") && ext == "dll"
        || name == "larp.exe"
}

fn write_direct_plugin(bytes: &[u8], asset_name: &str, staging: &Path) -> Result<(usize, usize)> {
    let path = Path::new(asset_name);
    ensure!(matches!(
        path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str(),
        "dll" | "asi"
    ), "l'asset singolo non è una DLL o ASI");
    ensure!(!is_blocked_file(path), "il pacchetto contiene una DLL di sistema/proxy non consentita");
    let name = path.file_name().context("nome asset non valido")?;
    let destination = staging.join(name);
    let mut file = OpenOptions::new().write(true).create_new(true).open(&destination)?;
    file.write_all(bytes)?;
    Ok((1, 0))
}

fn extract_zip(bytes: &[u8], staging: &Path) -> Result<(usize, usize)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("l'asset non è un archivio ZIP valido o supportato")?;
    ensure!(archive.len() <= MAX_ARCHIVE_FILES, "ZIP contiene troppi file (limite {MAX_ARCHIVE_FILES})");
    let mut total_bytes = 0u64;
    let mut plugin_files = 0usize;
    let mut data_files = 0usize;
    let mut plugin_names = HashSet::new();

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).with_context(|| format!("reading ZIP entry {index}"))?;
        if entry.is_dir() {
            continue;
        }
        if entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            bail!("ZIP contains a symbolic link; installation refused");
        }
        let relative = safe_relative_path(entry.name()).with_context(|| format!("unsafe ZIP path: {}", entry.name()))?;
        ensure!(!is_blocked_file(&relative), "il pacchetto contiene un eseguibile, script o DLL di sistema non consentito: {}", relative.display());
        let size = entry.size();
        ensure!(size <= MAX_SINGLE_FILE_BYTES, "un file del pacchetto supera il limite individuale di 200 MiB");
        total_bytes = total_bytes.saturating_add(size);
        ensure!(total_bytes <= MAX_EXTRACTED_BYTES, "contenuto estratto superiore al limite di 500 MiB");

        let ext = relative.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if ext == "dll" || ext == "asi" {
            let name = relative.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
            ensure!(plugin_names.insert(name), "due plugin della stessa mod hanno lo stesso nome file; il loader li confonderebbe");
            plugin_files += 1;
        } else {
            data_files += 1;
        }

        let destination = staging.join(&relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .with_context(|| format!("writing {}", destination.display()))?;
        let copied = std::io::copy(&mut entry, &mut output).with_context(|| format!("extracting {}", relative.display()))?;
        ensure!(copied == size, "dimensione estratta incoerente per {}", relative.display());
    }

    ensure!(plugin_files > 0, "il pacchetto non contiene file .dll o .asi caricabili da LARP");
    Ok((plugin_files, data_files))
}

fn existing_plugin_names(mods_directory: &Path) -> Result<HashSet<String>> {
    let mut names = HashSet::new();
    if !mods_directory.is_dir() {
        return Ok(names);
    }
    let mut pending = vec![(mods_directory.to_path_buf(), 0usize)];
    while let Some((directory, depth)) = pending.pop() {
        ensure!(depth <= 16, "cartella mod troppo annidata");
        for entry in fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                pending.push((path, depth + 1));
                continue;
            }
            if kind.is_file() {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                if (ext == "dll" || ext == "asi") && !path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase().ends_with(".off") {
                    names.insert(path.file_name().unwrap().to_string_lossy().to_ascii_lowercase());
                }
            }
        }
    }
    Ok(names)
}

fn plugin_files_in(directory: &Path) -> Result<Vec<(PathBuf, String, bool)>> {
    let mut pending = vec![(directory.to_path_buf(), 0usize)];
    let mut output = Vec::new();
    while let Some((current, depth)) = pending.pop() {
        ensure!(depth <= 16, "cartella mod troppo annidata");
        for entry in fs::read_dir(&current).with_context(|| format!("reading {}", current.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                pending.push((path, depth + 1));
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let lower = raw.to_ascii_lowercase();
            let (plugin_name, enabled) = if lower.ends_with(".dll.off") || lower.ends_with(".asi.off") {
                (raw[..raw.len() - 4].to_owned(), false)
            } else {
                (raw.to_owned(), true)
            };
            let plugin_lower = plugin_name.to_ascii_lowercase();
            if plugin_lower.ends_with(".dll") || plugin_lower.ends_with(".asi") {
                output.push((path, plugin_name, enabled));
            }
        }
    }
    output.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(output)
}

fn managed_package_path(mods_directory: &Path, package_directory: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = fs::canonicalize(mods_directory)
        .with_context(|| format!("reading mod directory {}", mods_directory.display()))?;
    let metadata = fs::symlink_metadata(package_directory)
        .with_context(|| format!("reading package {}", package_directory.display()))?;
    ensure!(metadata.file_type().is_dir() && !metadata.file_type().is_symlink(), "il pacchetto deve essere una cartella reale, non un collegamento simbolico");
    let package = fs::canonicalize(package_directory)
        .with_context(|| format!("resolving package {}", package_directory.display()))?;
    ensure!(package.parent() == Some(root.as_path()), "puoi gestire solo pacchetti direttamente dentro la cartella mod selezionata");
    ensure!(package.join("larp-mod.json").is_file(), "la cartella non contiene il manifesto di un pacchetto gestito da LARP");
    Ok((root, package))
}

/// Lists packages installed by this launcher. Folders without our manifest remain untouched.
pub fn installed_packages(mods_directory: &Path) -> Result<Vec<InstalledPackage>> {
    if !mods_directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut packages = Vec::new();
    for entry in fs::read_dir(mods_directory).with_context(|| format!("reading {}", mods_directory.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let directory = entry.path();
        let manifest = directory.join("larp-mod.json");
        if !manifest.is_file() {
            continue;
        }
        let value: Value = serde_json::from_slice(
            &fs::read(&manifest).with_context(|| format!("reading {}", manifest.display()))?
        ).with_context(|| format!("parsing {}", manifest.display()))?;
        let plugin_files = plugin_files_in(&directory)?;
        let total = plugin_files.len();
        let enabled_files = plugin_files.iter().filter(|(_, _, enabled)| *enabled).count();
        let fallback = directory.file_name().and_then(|n| n.to_str()).unwrap_or("Community mod");
        packages.push(InstalledPackage {
            name: value.get("name").and_then(Value::as_str).unwrap_or(fallback).to_owned(),
            directory,
            source: value.get("source").and_then(Value::as_str).unwrap_or("origine non specificata").to_owned(),
            checksum_verified: value.get("checksum_verified").and_then(Value::as_bool).unwrap_or(false),
            plugin_files: total,
            enabled_files,
        });
    }
    packages.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(packages)
}

/// Turns every DLL/ASI in a package on or off as one operation. Activation is refused
/// when it would shadow another active plugin with the same basename. Failed renames roll back.
pub fn set_package_enabled(mods_directory: &Path, package_directory: &Path, enabled: bool) -> Result<()> {
    let (root, package) = managed_package_path(mods_directory, package_directory)?;
    let files = plugin_files_in(&package)?;
    ensure!(!files.is_empty(), "il pacchetto non contiene DLL o ASI gestibili");

    let external_names = if enabled {
        let mut names = HashSet::new();
        let mut pending = vec![root.clone()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(&current).with_context(|| format!("reading {}", current.display()))? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if kind.is_dir() {
                    if path != package {
                        pending.push(path);
                    }
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let lower = raw.to_ascii_lowercase();
                if lower.ends_with(".dll") || lower.ends_with(".asi") {
                    names.insert(lower);
                }
            }
        }
        names
    } else {
        HashSet::new()
    };

    let mut moves = Vec::new();
    let mut target_names = HashSet::new();
    for (path, plugin_name, was_enabled) in files {
        let key = plugin_name.to_ascii_lowercase();
        ensure!(target_names.insert(key.clone()), "il pacchetto contiene due plugin con lo stesso nome");
        if was_enabled == enabled {
            continue;
        }
        if enabled {
            ensure!(!external_names.contains(&key), "conflitto: un altro pacchetto attivo contiene già {plugin_name}");
        }
        let old_name = path.file_name().context("plugin senza nome file")?.to_string_lossy().into_owned();
        let new_name = if enabled {
            old_name[..old_name.len() - 4].to_owned()
        } else {
            format!("{old_name}.off")
        };
        let destination = path.with_file_name(new_name);
        ensure!(!destination.exists(), "destinazione già esistente: {}", destination.display());
        moves.push((path, destination));
    }

    let mut completed: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (from, to) in moves {
        if let Err(error) = fs::rename(&from, &to) {
            for (original, renamed) in completed.iter().rev() {
                let _ = fs::rename(renamed, original);
            }
            return Err(error).with_context(|| format!("rinomina di {} non riuscita; ripristinate le modifiche precedenti", from.display()));
        }
        completed.push((from, to));
    }
    Ok(())
}

/// Removes only a direct child carrying this launcher's package manifest.
pub fn remove_installed_package(mods_directory: &Path, package_directory: &Path) -> Result<()> {
    let (_, package) = managed_package_path(mods_directory, package_directory)?;
    fs::remove_dir_all(&package).with_context(|| format!("removing {}", package.display()))?;
    Ok(())
}

fn install_payload(
    bytes: &[u8],
    asset_name: &str,
    slug: &str,
    name: &str,
    source: &str,
    mods_directory: &Path,
    checksum_verified: bool,
) -> Result<InstallReport> {
    ensure!(!bytes.is_empty(), "il pacchetto scaricato è vuoto");
    ensure!(bytes.len() as u64 <= MAX_DOWNLOAD_BYTES, "il pacchetto supera il limite di 200 MiB");
    fs::create_dir_all(mods_directory).with_context(|| format!("creating {}", mods_directory.display()))?;

    let folder_name = slugify(slug);
    let destination = mods_directory.join(&folder_name);
    ensure!(!destination.exists(), "esiste già una mod chiamata {folder_name}; disattivala o rimuovila prima di reinstallare");
    let current = existing_plugin_names(mods_directory)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let staging = mods_directory.join(format!(".install-{}-{}-{stamp}", folder_name, std::process::id()));
    fs::create_dir(&staging).with_context(|| format!("creating staging folder {}", staging.display()))?;

    let result = (|| -> Result<InstallReport> {
        let (plugin_files, data_files) = if asset_name.to_ascii_lowercase().ends_with(".zip") || bytes.starts_with(b"PK\x03\x04") {
            extract_zip(bytes, &staging)?
        } else {
            write_direct_plugin(bytes, asset_name, &staging)?
        };

        // Refuse basename collisions with already installed packages: the runtime de-duplicates
        // DLL/ASI names globally and otherwise one mod would silently shadow another.
        let installed = existing_plugin_names(&staging)?;
        for plugin in &installed {
            ensure!(!current.contains(plugin), "conflitto: un altro pacchetto installato contiene già {plugin}");
        }

        let metadata = serde_json::json!({
            "name": name,
            "source": source,
            "checksum_verified": checksum_verified,
            "installed_at_unix": stamp / 1_000_000_000u128,
            "plugin_files": plugin_files,
            "data_files": data_files
        });
        fs::write(staging.join("larp-mod.json"), serde_json::to_vec_pretty(&metadata)?)?;

        fs::rename(&staging, &destination).with_context(|| format!("moving package into {}", destination.display()))?;
        Ok(InstallReport {
            name: name.to_owned(),
            directory: destination.clone(),
            plugin_files,
            data_files,
            checksum_verified,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

/// Downloads the official SDL3 3.4.22 x64 runtime, verifies its published SHA-256,
/// and copies only SDL3.dll. This is a user-mode controller runtime, not a system driver.
pub fn install_sdl3_runtime(destination_directory: &Path) -> Result<PathBuf> {
    let http = client()?;
    let response = http.get(SDL3_URL).send().context("downloading SDL3 from the official GitHub release")?;
    let bytes = response_bytes(response, 16 * 1024 * 1024)?;
    ensure!(sha256(&bytes).eq_ignore_ascii_case(SDL3_SHA256), "SHA-256 SDL3 non corrispondente: download rifiutato");

    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("official SDL3 archive is not a valid ZIP")?;
    let mut library = None;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        if entry.is_dir() || !entry.name().replace('\\', "/").ends_with("/SDL3.dll") && entry.name() != "SDL3.dll" {
            continue;
        }
        ensure!(entry.size() <= 8 * 1024 * 1024, "SDL3.dll exceeds the expected size");
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes)?;
        library = Some(bytes);
        break;
    }
    let library = library.context("SDL3.dll not found in the official x64 archive")?;
    fs::create_dir_all(destination_directory)?;
    let destination = destination_directory.join("SDL3.dll");
    let temporary = destination_directory.join("SDL3.dll.new");
    fs::write(&temporary, &library)?;
    if destination.exists() {
        fs::remove_file(&destination)?;
    }
    fs::rename(&temporary, &destination)?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_github_mods_and_filters_flagged_or_archived_repositories() {
        let catalogue = serde_json::json!({
            "mods": [
                {"id":"good","name":"Good Mod","repo":"author/good","category":"tools","gh":{"description":"ok","archived":false}},
                {"id":"bad","name":"Bad Mod","repo":"author/bad","category":"tools","gh":{"archived":false}},
                {"id":"archived","repo":"author/old","category":"tools","gh":{"archived":true}},
                {"id":"native","repo":"author/launcher","category":"launchers","gh":{"archived":false}},
                {"id":"external","repo":"forge/user","forge":true,"category":"tools","gh":{"archived":false}}
            ]
        });
        let tracker = serde_json::json!({"flagged":[{"members":["author/bad"]}]});
        let mods = parse_catalogue(&catalogue, &tracker);
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].repo, "author/good");
    }

    #[test]
    fn repository_parser_rejects_non_github_urls_and_nested_paths() {
        assert_eq!(parse_github_repository("https://github.com/Owner/Mod.git").unwrap(), "owner/mod");
        assert!(parse_github_repository("https://example.com/owner/mod").is_err());
        assert!(parse_github_repository("https://github.com/owner/mod/releases").is_err());
        assert!(parse_github_repository("owner/../mod").is_err());
    }

    #[test]
    fn zip_paths_cannot_escape_the_mod_folder_or_use_windows_devices() {
        assert!(safe_relative_path("bin/plugin.dll").is_ok());
        assert!(safe_relative_path("../plugin.dll").is_err());
        assert!(safe_relative_path("C:/Windows/plugin.dll").is_err());
        assert!(safe_relative_path("CON/plugin.dll").is_err());
        assert!(safe_relative_path("/root/plugin.dll").is_err());
    }

    fn unique_test_root(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "larp-modstore-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn write_package_manifest(directory: &Path, name: &str) {
        fs::create_dir_all(directory).unwrap();
        fs::write(
            directory.join("larp-mod.json"),
            serde_json::json!({
                "name": name,
                "source": "test fixture",
                "checksum_verified": true
            }).to_string(),
        ).unwrap();
    }

    #[test]
    fn managed_package_can_be_disabled_enabled_listed_and_removed() {
        let root = unique_test_root("lifecycle");
        let package = root.join("sample-mod");
        write_package_manifest(&package, "Sample Mod");
        fs::write(package.join("one.dll"), b"one").unwrap();
        fs::write(package.join("two.asi"), b"two").unwrap();

        let listed = installed_packages(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Sample Mod");
        assert_eq!(listed[0].plugin_files, 2);
        assert_eq!(listed[0].enabled_files, 2);

        set_package_enabled(&root, &package, false).unwrap();
        assert!(package.join("one.dll.off").is_file());
        assert!(package.join("two.asi.off").is_file());
        assert_eq!(installed_packages(&root).unwrap()[0].enabled_files, 0);

        set_package_enabled(&root, &package, true).unwrap();
        assert!(package.join("one.dll").is_file());
        assert!(package.join("two.asi").is_file());
        assert_eq!(installed_packages(&root).unwrap()[0].enabled_files, 2);

        remove_installed_package(&root, &package).unwrap();
        assert!(!package.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn package_activation_refuses_a_plugin_name_collision() {
        let root = unique_test_root("collision");
        let first = root.join("first-mod");
        let second = root.join("second-mod");
        write_package_manifest(&first, "First");
        write_package_manifest(&second, "Second");
        fs::write(first.join("shared.dll"), b"first").unwrap();
        fs::write(second.join("shared.dll.off"), b"second").unwrap();

        let error = set_package_enabled(&root, &second, true).unwrap_err().to_string();
        assert!(error.contains("conflitto"));
        assert!(second.join("shared.dll.off").is_file());
        assert!(!second.join("shared.dll").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn package_removal_refuses_unmanaged_folders_and_paths_outside_root() {
        let root = unique_test_root("boundaries");
        fs::create_dir_all(&root).unwrap();
        let unmanaged = root.join("unmanaged");
        fs::create_dir_all(&unmanaged).unwrap();
        let outside = unique_test_root("outside");
        write_package_manifest(&outside, "Outside");
        assert!(remove_installed_package(&root, &unmanaged).is_err());
        assert!(remove_installed_package(&root, &outside).is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn slug_is_safe_and_stable() {
        assert_eq!(slugify("My Cool Mod!"), "my-cool-mod");
        assert_eq!(slugify("////"), "community-mod");
    }
}
