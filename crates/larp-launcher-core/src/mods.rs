use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModKind {
    Dll,
    Asi,
}

impl ModKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dll => "DLL",
            Self::Asi => "ASI",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModFile {
    pub path: PathBuf,
    pub file_name: String,
    pub kind: ModKind,
    pub enabled: bool,
    /// One-based order among files the current loader will actually load.
    pub load_order: Option<usize>,
    /// A previous directory already supplied an enabled file with this name.
    pub shadowed: bool,
}

/// The exact folders searched by apps/larp/src/mods.rs, in precedence order.
pub fn mod_directories(larp_executable: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(binary_directory) = larp_executable.parent() {
        if let Some(root) = binary_directory.parent() {
            directories.push(root.join("mods"));
        }
        directories.push(binary_directory.join("mods"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        directories.push(local.join("larp").join("mods"));
    }
    directories
}

/// Lists active and .off files from the legacy folders in runtime precedence order.
pub fn scan_mods(larp_executable: &Path) -> Vec<ModFile> {
    scan_directories(mod_directories(larp_executable))
}

/// Lists active and .off files with a user-selected package root before the legacy folders.
/// Each package may have its own subdirectory; symlinks are never followed.
pub fn scan_mods_in(larp_executable: &Path, custom_directory: &Path) -> Vec<ModFile> {
    let mut directories = vec![custom_directory.to_path_buf()];
    directories.extend(mod_directories(larp_executable));
    scan_directories(directories)
}

fn scan_directories(directories: Vec<PathBuf>) -> Vec<ModFile> {
    let mut output = Vec::new();
    let mut active_names = HashSet::new();
    let mut load_order = 0usize;
    let mut seen_directories = HashSet::new();

    for directory in directories {
        if !seen_directories.insert(directory.clone()) {
            continue;
        }
        let mut files = Vec::new();
        collect_mod_files(&directory, 0, &mut files);
        files.sort();

        for path in files {
            let Some((file_name, kind, enabled)) = mod_details(&path) else {
                continue;
            };
            let key = file_name.to_ascii_lowercase();
            let load_order_for_file = if enabled && active_names.insert(key) {
                load_order += 1;
                Some(load_order)
            } else {
                None
            };
            let shadowed = enabled && load_order_for_file.is_none();
            output.push(ModFile {
                path,
                file_name,
                kind,
                enabled,
                load_order: load_order_for_file,
                shadowed,
            });
        }
    }
    output
}

fn collect_mod_files(directory: &Path, depth: usize, output: &mut Vec<PathBuf>) {
    if depth > 16 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            collect_mod_files(&path, depth + 1, output);
        } else if kind.is_file() && mod_details(&path).is_some() {
            output.push(path);
        }
    }
}

fn mod_details(path: &Path) -> Option<(String, ModKind, bool)> {
    let raw = path.file_name()?.to_string_lossy().into_owned();
    let (name, enabled) = if raw.to_ascii_lowercase().ends_with(".off") {
        (&raw[..raw.len() - 4], false)
    } else {
        (raw.as_str(), true)
    };
    let lower = name.to_ascii_lowercase();
    let kind = if lower.ends_with(".dll") {
        ModKind::Dll
    } else if lower.ends_with(".asi") {
        ModKind::Asi
    } else {
        return None;
    };
    Some((name.to_owned(), kind, enabled))
}

/// Enables or disables a mod by appending/removing .off. The runtime ignores the renamed
/// file because its extension is no longer .dll or .asi.
pub fn set_enabled(path: &Path, enabled: bool) -> io::Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "mod path has no file name"))?
        .to_string_lossy()
        .into_owned();
    let is_disabled = file_name.to_ascii_lowercase().ends_with(".off");
    if is_disabled == !enabled {
        return Ok(path.to_path_buf());
    }

    let replacement = if enabled {
        file_name[..file_name.len() - 4].to_owned()
    } else {
        format!("{file_name}.off")
    };
    let destination = path.with_file_name(replacement);
    if destination.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", destination.display()),
        ));
    }
    std::fs::rename(path, &destination)?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_a_mod_appends_off_after_its_real_extension() {
        let folder = std::env::temp_dir().join(format!("larp-launcher-mods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let active = folder.join("Example.asi");
        std::fs::write(&active, b"placeholder").unwrap();
        let disabled = set_enabled(&active, false).unwrap();
        assert_eq!(disabled.file_name().unwrap(), "Example.asi.off");
        assert!(disabled.is_file());
        assert!(mod_details(&disabled).is_some_and(|(_, _, enabled)| !enabled));
        let restored = set_enabled(&disabled, true).unwrap();
        assert_eq!(restored, active);
        assert!(active.is_file());
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn disabled_files_are_not_recognised_as_active_dlls() {
        let path = Path::new("test.dll.off");
        assert_eq!(mod_details(path).map(|(_, _, enabled)| enabled), Some(false));
        assert_eq!(mod_details(Path::new("test.dll")).map(|(_, _, enabled)| enabled), Some(true));
        assert!(mod_details(Path::new("install.exe")).is_none());
    }
}
