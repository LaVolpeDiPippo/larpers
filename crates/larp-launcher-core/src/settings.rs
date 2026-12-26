use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::display::validate_resolution;

/// The data path mirrors apps/larp/src/run.rs:
/// <LARP_DATA_DIR>/<TitleId>/settings.ini.
pub fn title_settings_path(data_directory: &Path, game_directory: &Path) -> PathBuf {
    let manifest = game_directory.join("MicrosoftGame.config");
    let title_id = std::fs::read_to_string(manifest)
        .ok()
        .and_then(|text| parse_title_id(&text))
        .unwrap_or(0);
    data_directory.join(format!("{title_id:08X}")).join("settings.ini")
}

fn parse_title_id(text: &str) -> Option<u32> {
    let open = text.find("<TitleId>")? + "<TitleId>".len();
    let close = text[open..].find("</TitleId>")? + open;
    u32::from_str_radix(text[open..close].trim(), 16).ok()
}

fn parse_entry(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with([';', '#', '[']) {
        return None;
    }
    let (key, value) = trimmed.split_once('=')?;
    let value = value.split([';', '#']).next().unwrap_or("").trim();
    Some((key.trim(), value))
}

/// Decodes the same encodings accepted by the LARP runtime: UTF-8 (with or
/// without BOM), UTF-16 LE/BE with BOM, and replacement for malformed bytes.
fn decode_settings(bytes: &[u8]) -> String {
    fn decode_utf16(rest: &[u8], word: fn([u8; 2]) -> u16) -> String {
        let mut words = rest.chunks_exact(2);
        let text: String = char::decode_utf16(
            words.by_ref().map(|pair| word([pair[0], pair[1]])),
        )
        .map(|character| character.unwrap_or('\u{FFFD}'))
        .collect();
        if words.remainder().is_empty() {
            text
        } else {
            format!("{text}\u{FFFD}")
        }
    }

    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => decode_utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => decode_utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    text.strip_prefix('\u{FEFF}')
        .unwrap_or(&text)
        .trim_end_matches('\0')
        .to_owned()
}

fn read_settings_text(path: &Path) -> io::Result<String> {
    Ok(decode_settings(&std::fs::read(path)?))
}

/// Reads the last resolution entry, matching the runtime parser's last-value-wins rule.
pub fn read_resolution(path: &Path) -> io::Result<String> {
    let text = match read_settings_text(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok("default".to_owned()),
        Err(error) => return Err(error),
    };
    let mut resolution = "default";
    for line in text.lines() {
        if let Some((key, value)) = parse_entry(line) {
            if key == "resolution" {
                resolution = if value.is_empty() { "default" } else { value };
            }
        }
    }
    Ok(resolution.to_owned())
}

/// Changes the title settings file without discarding comments or unrelated keys.
/// The value "default" delegates to the game's own saved resolution; other values must
/// be in LARP's current settings catalogue so a launcher choice cannot be silently ignored.
pub fn write_resolution(path: &Path, value: &str) -> Result<()> {
    let value = value.trim();
    if !value.eq_ignore_ascii_case("default") {
        validate_resolution(value)?;
    }

    let original = match read_settings_text(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let newline = if original.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = original.lines().map(str::to_owned).collect();
    set_key(&mut lines, "resolution", value);

    let mut output = lines.join(newline);
    output.push_str(newline);

    let parent = path.parent().context("settings.ini has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating {}", parent.display()))?;

    // Keep an untouched copy before the first launcher edit. F10 changes remain authoritative
    // afterwards because the launcher reads settings.ini again instead of pinning an env var.
    let backup = path.with_file_name("settings.ini.launcher-backup");
    if path.is_file() && !backup.exists() {
        std::fs::copy(path, &backup)
            .with_context(|| format!("backing up {}", path.display()))?;
    }

    let temporary = path.with_file_name("settings.ini.launcher-new");
    std::fs::write(&temporary, output.as_bytes())
        .with_context(|| format!("writing {}", temporary.display()))?;
    std::fs::rename(&temporary, path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn set_key(lines: &mut Vec<String>, key: &str, value: &str) {
    let replacement = format!("{key} = {value}");
    if let Some(index) = lines
        .iter()
        .rposition(|line| parse_entry(line).is_some_and(|(found, _)| found == key))
    {
        lines[index] = replacement;
        return;
    }

    let section = "[picture]";
    if let Some(start) = lines.iter().position(|line| line.trim() == section) {
        let end = lines[start + 1..]
            .iter()
            .position(|line| line.trim().starts_with('['))
            .map_or(lines.len(), |offset| start + 1 + offset);
        let after = (start + 1..end)
            .rev()
            .find(|&index| parse_entry(&lines[index]).is_some())
            .unwrap_or(start);
        lines.insert(after + 1, replacement);
    } else {
        lines.push(String::new());
        lines.push(section.to_owned());
        lines.push(replacement);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("larp-launcher-settings-{}-{serial}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
        let mut bytes = if little_endian { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
        bytes.extend(text.encode_utf16().flat_map(|unit| {
            if little_endian { unit.to_le_bytes() } else { unit.to_be_bytes() }
        }));
        bytes
    }

    #[test]
    fn writes_resolution_without_destroying_other_settings_or_comments() {
        let dir = scratch();
        let path = dir.join("settings.ini");
        std::fs::write(
            &path,
            "; keep this comment\r\n[picture]\r\nupscaler = fsr\r\nresolution = 1920x1080\r\n[untested]\r\nshadow_quality = high\r\n",
        )
        .unwrap();

        write_resolution(&path, "3440x1440").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("; keep this comment"));
        assert!(text.contains("upscaler = fsr"));
        assert!(text.contains("resolution = 3440x1440"));
        assert!(text.contains("shadow_quality = high"));
        assert!(dir.join("settings.ini.launcher-backup").is_file());
        assert_eq!(read_resolution(&path).unwrap(), "3440x1440");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn replaces_the_last_duplicate_resolution_entry_like_the_runtime() {
        let dir = scratch();
        let path = dir.join("settings.ini");
        std::fs::write(&path, "[picture]\nresolution = 1920x1080\nresolution = 2560x1440\n").unwrap();
        write_resolution(&path, "3840x2160").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("resolution =").count(), 2);
        assert!(text.ends_with("resolution = 3840x2160\n"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn creates_the_picture_section_when_no_settings_file_exists() {
        let dir = scratch();
        let path = dir.join("nested").join("settings.ini");
        write_resolution(&path, "2560x1440").unwrap();
        assert_eq!(read_resolution(&path).unwrap(), "2560x1440");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn decodes_utf16_little_endian_and_big_endian_settings_like_the_runtime() {
        let dir = scratch();
        let path = dir.join("settings.ini");
        let text = "; preserved comment\r\n[picture]\r\nresolution = 1920x1080\r\nupscaler = fsr\r\n";
        for little_endian in [true, false] {
            std::fs::write(&path, utf16(text, little_endian)).unwrap();
            assert_eq!(read_resolution(&path).unwrap(), "1920x1080");
            write_resolution(&path, "3440x1440").unwrap();
            let rewritten = std::fs::read_to_string(&path).unwrap();
            assert!(rewritten.contains("; preserved comment"));
            assert!(rewritten.contains("resolution = 3440x1440"));
            assert!(rewritten.contains("upscaler = fsr"));
            // A second pass also proves the normalized UTF-8 form remains readable.
            assert_eq!(read_resolution(&path).unwrap(), "3440x1440");
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(dir.join("settings.ini.launcher-backup"));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_the_title_id_using_the_same_hexadecimal_convention_as_run_rs() {
        assert_eq!(parse_title_id("<Game><TitleId>7952987A</TitleId></Game>"), Some(0x7952_987A));
    }
}
