use std::process::Command;

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;

use crate::layout::LayoutController;

#[derive(Default)]
pub struct X11LayoutController;

impl LayoutController for X11LayoutController {
    fn backend_name(&self) -> &'static str {
        "x11-command"
    }

    fn current_layout(&self) -> Result<Layout> {
        let output = Command::new("setxkbmap")
            .arg("-query")
            .output()
            .context("failed to run setxkbmap -query")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let layout_line = stdout
            .lines()
            .find(|line| line.trim_start().starts_with("layout:"))
            .ok_or_else(|| anyhow!("layout line missing in setxkbmap output"))?;

        if layout_line.contains("ru") {
            Ok(Layout::Ru)
        } else {
            Ok(Layout::EnUs)
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        let value = match layout {
            Layout::EnUs => "us",
            Layout::Ru => "ru",
        };

        let status = Command::new("setxkbmap")
            .arg(value)
            .status()
            .with_context(|| format!("failed to switch X11 layout to {value}"))?;

        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("setxkbmap exited with non-zero status"))
        }
    }
}
