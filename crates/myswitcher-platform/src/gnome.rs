use std::process::Command;

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;

use crate::layout::LayoutController;

pub struct GnomeLayoutController;

impl Default for GnomeLayoutController {
    fn default() -> Self {
        Self::new()
    }
}

impl GnomeLayoutController {
    pub fn new() -> Self {
        Self
    }
}

impl LayoutController for GnomeLayoutController {
    fn backend_name(&self) -> &'static str {
        "gnome-gsettings"
    }

    fn current_layout(&self) -> Result<Layout> {
        let output = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.input-sources", "current"])
            .output()
            .context("failed to run gsettings get current input source")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let current_index: u32 = stdout
            .trim()
            .parse()
            .context("failed to parse current input source index")?;

        let sources_output = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.input-sources", "sources"])
            .output()
            .context("failed to run gsettings get input sources")?;
        let sources_stdout = String::from_utf8_lossy(&sources_output.stdout);

        let layout_code = parse_gnome_sources(&sources_stdout, current_index as usize)
            .ok_or_else(|| anyhow!("failed to parse layout from gnome sources"))?;
        layout_from_code(&layout_code)
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        let target_index = match layout {
            Layout::EnUs => 0u32,
            Layout::Ru => 1,
            Layout::Other(_) => 0,
        };
        let status = Command::new("gsettings")
            .args([
                "set",
                "org.gnome.desktop.input-sources",
                "current",
                &target_index.to_string(),
            ])
            .status()
            .context("failed to run gsettings set current input source")?;
        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("gsettings set exited with non-zero status"))
        }
    }
}

/// Parse gsettings output like `[('xkb', 'us'), ('xkb', 'ru')]`
fn parse_gnome_sources(output: &str, index: usize) -> Option<String> {
    let trimmed = output.trim().trim_start_matches('[').trim_end_matches(']');
    let entries: Vec<&str> = trimmed.split("),").collect();
    entries.get(index).and_then(|entry| {
        let cleaned = entry.trim().trim_start_matches('(').trim_end_matches(')');
        let parts: Vec<&str> = cleaned.split(',').collect();
        parts
            .last()
            .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
    })
}

fn layout_from_code(code: &str) -> Result<Layout> {
    match code.to_lowercase().as_str() {
        "us" | "en" | "en_us" => Ok(Layout::EnUs),
        "ru" | "ru_ru" => Ok(Layout::Ru),
        _ => Err(anyhow!("unsupported layout code: {code}")),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_gnome_sources;

    #[test]
    fn parses_gnome_sources() {
        let output = "[('xkb', 'us'), ('xkb', 'ru')]";
        assert_eq!(parse_gnome_sources(output, 0), Some("us".to_string()));
        assert_eq!(parse_gnome_sources(output, 1), Some("ru".to_string()));
    }

    #[test]
    fn parses_gnome_sources_with_spaces() {
        let output = "[('xkb', 'de'), ('xkb', 'us'), ('xkb', 'ru')]";
        assert_eq!(parse_gnome_sources(output, 0), Some("de".to_string()));
        assert_eq!(parse_gnome_sources(output, 2), Some("ru".to_string()));
    }
}
