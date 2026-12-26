use anyhow::{bail, ensure, Result};
use larp_game::settings::SETTINGS;

/// The launcher offers only dimensions understood by the active LARP runtime.
/// This list is read from the same catalogue used by the F10 menu.
pub fn supported_resolutions() -> Vec<&'static str> {
    SETTINGS
        .iter()
        .find(|setting| setting.key == "resolution")
        .map(|setting| setting.choices.iter().map(|choice| choice.text).collect())
        .unwrap_or_default()
}

pub fn parse_resolution(value: &str) -> Result<(u32, u32)> {
    let (width, height) = value
        .trim()
        .split_once('x')
        .ok_or_else(|| anyhow::anyhow!("Risoluzione non valida: usa larghezza x altezza."))?;
    let width: u32 = width.parse()?;
    let height: u32 = height.parse()?;
    ensure!((640..=16384).contains(&width), "Larghezza fuori dai limiti supportati.");
    ensure!((480..=8640).contains(&height), "Altezza fuori dai limiti supportati.");
    Ok((width, height))
}

pub fn validate_resolution(value: &str) -> Result<()> {
    let value = value.trim();
    parse_resolution(value)?;
    if !supported_resolutions().iter().any(|known| *known == value) {
        bail!(
            "Questa build LARP accetta queste risoluzioni: {}. La dimensione richiesta non è nel catalogo del runtime.",
            supported_resolutions().join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_resolutions_are_taken_from_the_runtime_catalogue() {
        let values = supported_resolutions();
        assert_eq!(values.len(), 7);
        assert!(values.contains(&"1920x1080"));
        assert!(values.contains(&"3440x1440"));
    }

    #[test]
    fn validates_only_resolutions_the_runtime_can_apply() {
        assert_eq!(parse_resolution("2560x1440").unwrap(), (2560, 1440));
        assert!(validate_resolution("2560x1440").is_ok());
        assert!(validate_resolution("1600x900").is_err());
        assert!(validate_resolution("99999x900").is_err());
        assert!(validate_resolution("1920*1080").is_err());
    }
}
