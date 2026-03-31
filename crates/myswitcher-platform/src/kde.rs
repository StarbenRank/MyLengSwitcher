use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use myswitcher_core::Layout;

use crate::layout::LayoutController;

#[derive(Default)]
pub struct KdeLayoutController;

impl LayoutController for KdeLayoutController {
    fn backend_name(&self) -> &'static str {
        "kde-dbus"
    }

    fn current_layout(&self) -> Result<Layout> {
        let index = query_layout_index()?;
        let layouts = query_layouts()?;
        layouts
            .get(index)
            .copied()
            .ok_or_else(|| anyhow!("kde layout index {index} is out of bounds"))
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        let layouts = query_layouts()?;
        let Some(index) = layouts.iter().position(|candidate| *candidate == layout) else {
            bail!(
                "requested layout {} is not configured in KDE",
                layout.as_code()
            );
        };

        if command_exists("qdbus6") {
            let output = Command::new("qdbus6")
                .args([
                    "org.kde.keyboard",
                    "/Layouts",
                    "setLayout",
                    &index.to_string(),
                ])
                .output()
                .context("failed to call qdbus6 setLayout")?;

            if !output.status.success() {
                bail!(
                    "qdbus6 setLayout failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }

            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.trim() == "true" {
                return Ok(());
            }

            bail!(
                "qdbus6 setLayout returned unexpected output: {}",
                stdout.trim()
            );
        }

        let output = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.kde.keyboard",
                "--object-path",
                "/Layouts",
                "--method",
                "org.kde.KeyboardLayouts.setLayout",
                &index.to_string(),
            ])
            .output()
            .context("failed to call gdbus setLayout")?;

        if !output.status.success() {
            bail!(
                "gdbus setLayout failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.contains("true") {
            Ok(())
        } else {
            bail!(
                "gdbus setLayout returned unexpected output: {}",
                stdout.trim()
            )
        }
    }
}

fn query_layout_index() -> Result<usize> {
    if command_exists("qdbus6") {
        let output = Command::new("qdbus6")
            .args(["org.kde.keyboard", "/Layouts", "getLayout"])
            .output()
            .context("failed to call qdbus6 getLayout")?;

        if !output.status.success() {
            bail!(
                "qdbus6 getLayout failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        return stdout
            .trim()
            .parse::<usize>()
            .context("failed to parse qdbus6 getLayout output");
    }

    let output = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.kde.keyboard",
            "--object-path",
            "/Layouts",
            "--method",
            "org.kde.KeyboardLayouts.getLayout",
        ])
        .output()
        .context("failed to call gdbus getLayout")?;

    if !output.status.success() {
        bail!(
            "gdbus getLayout failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    parse_gdbus_layout_index(&String::from_utf8_lossy(&output.stdout))
}

fn query_layouts() -> Result<Vec<Layout>> {
    if command_exists("qdbus6") {
        let output = Command::new("qdbus6")
            .args([
                "--literal",
                "org.kde.keyboard",
                "/Layouts",
                "getLayoutsList",
            ])
            .output()
            .context("failed to call qdbus6 getLayoutsList")?;

        if !output.status.success() {
            bail!(
                "qdbus6 getLayoutsList failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        return parse_qdbus_layouts(&String::from_utf8_lossy(&output.stdout));
    }

    let output = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.kde.keyboard",
            "--object-path",
            "/Layouts",
            "--method",
            "org.kde.KeyboardLayouts.getLayoutsList",
        ])
        .output()
        .context("failed to call gdbus getLayoutsList")?;

    if !output.status.success() {
        bail!(
            "gdbus getLayoutsList failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    parse_gdbus_layouts(&String::from_utf8_lossy(&output.stdout))
}

fn command_exists(name: &str) -> bool {
    Command::new("sh")
        .args(["-lc", &format!("command -v {name} >/dev/null 2>&1")])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn parse_layout_code(code: &str) -> Option<Layout> {
    match code {
        "us" | "en" | "en_US" => Some(Layout::EnUs),
        "ru" | "ru_RU" => Some(Layout::Ru),
        _ => None,
    }
}

fn parse_qdbus_layouts(raw: &str) -> Result<Vec<Layout>> {
    let mut layouts = Vec::new();
    let marker = "Argument: (sss) \"";
    let mut rest = raw;

    while let Some(index) = rest.find(marker) {
        rest = &rest[index + marker.len()..];
        let Some(end) = rest.find('"') else {
            break;
        };

        if let Some(layout) = parse_layout_code(&rest[..end]) {
            layouts.push(layout);
        }

        rest = &rest[end + 1..];
    }

    if layouts.is_empty() {
        bail!(
            "failed to parse KDE layouts from qdbus output: {}",
            raw.trim()
        );
    }

    Ok(layouts)
}

fn parse_gdbus_layouts(raw: &str) -> Result<Vec<Layout>> {
    let mut layouts = Vec::new();
    let marker = "('";
    let mut rest = raw;

    while let Some(index) = rest.find(marker) {
        rest = &rest[index + marker.len()..];
        let Some(end) = rest.find('\'') else {
            break;
        };

        if let Some(layout) = parse_layout_code(&rest[..end]) {
            layouts.push(layout);
        }

        rest = &rest[end + 1..];
    }

    if layouts.is_empty() {
        bail!(
            "failed to parse KDE layouts from gdbus output: {}",
            raw.trim()
        );
    }

    Ok(layouts)
}

fn parse_gdbus_layout_index(raw: &str) -> Result<usize> {
    let marker = "uint32 ";
    let Some(index) = raw.find(marker) else {
        bail!(
            "failed to parse layout index from gdbus output: {}",
            raw.trim()
        );
    };

    let rest = &raw[index + marker.len()..];
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        bail!(
            "failed to parse layout index from gdbus output: {}",
            raw.trim()
        );
    }

    digits
        .parse::<usize>()
        .context("failed to parse KDE layout index")
}

#[cfg(test)]
mod tests {
    use super::{parse_gdbus_layout_index, parse_gdbus_layouts, parse_qdbus_layouts};
    use myswitcher_core::Layout;

    #[test]
    fn parses_qdbus_layouts() {
        let layouts = parse_qdbus_layouts(
            "[Argument: a(sss) {[Argument: (sss) \"us\", \"\", \"English\"], [Argument: (sss) \"ru\", \"\", \"Russian\"]}]",
        )
        .expect("qdbus layouts");
        assert_eq!(layouts, vec![Layout::EnUs, Layout::Ru]);
    }

    #[test]
    fn parses_gdbus_layouts() {
        let layouts = parse_gdbus_layouts("([('us', '', 'English'), ('ru', '', 'Russian')],)")
            .expect("gdbus layouts");
        assert_eq!(layouts, vec![Layout::EnUs, Layout::Ru]);
    }

    #[test]
    fn parses_gdbus_layout_index() {
        let index = parse_gdbus_layout_index("(uint32 1,)").expect("layout index");
        assert_eq!(index, 1);
    }
}
