use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use zbus::blocking::{Connection, Proxy};

use myswitcher_core::Layout;

use crate::layout::LayoutController;

const DEFAULT_KDE_SERVICE: &str = "org.kde.keyboard";
const KDE_PATH: &str = "/Layouts";
const KDE_INTERFACE: &str = "org.kde.KeyboardLayouts";

pub struct KdeLayoutController {
    connection: Option<Connection>,
    service: String,
    layouts_cache: Mutex<Option<Vec<Layout>>>,
}

impl Default for KdeLayoutController {
    fn default() -> Self {
        Self::new(DEFAULT_KDE_SERVICE)
    }
}

impl KdeLayoutController {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            connection: Connection::session().ok(),
            service: service.into(),
            layouts_cache: Mutex::new(None),
        }
    }
}

impl LayoutController for KdeLayoutController {
    fn backend_name(&self) -> &'static str {
        "kde-dbus"
    }

    fn current_layout(&self) -> Result<Layout> {
        let index = self.query_layout_index()?;
        match self.query_layouts()?.get(index).cloned() {
            Some(layout) => Ok(layout),
            None => {
                // Индекс вышел за пределы кэшированного списка: набор
                // раскладок в KDE изменился, кэш устарел — сбрасываем и
                // пробуем один раз со свежим списком.
                *self.layouts_cache.lock() = None;
                let layouts = self.query_layouts()?;
                layouts
                    .get(index)
                    .cloned()
                    .ok_or_else(|| anyhow!("kde layout index {index} is out of bounds"))
            }
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        if let Err(error) = self.try_switch_to(layout) {
            // Неудачная смена (раскладки нет в списке, отказ DBus, ошибка
            // qdbus6/gdbus) может означать устаревший список раскладок —
            // сбрасываем кэш, чтобы следующий вызов получил свежие данные.
            *self.layouts_cache.lock() = None;
            return Err(error);
        }
        Ok(())
    }
}

impl KdeLayoutController {
    fn try_switch_to(&self, layout: Layout) -> Result<()> {
        let layouts = self.query_layouts()?;
        let Some(index) = layouts.iter().position(|candidate| *candidate == layout) else {
            bail!(
                "requested layout {} is not configured in KDE",
                layout.as_code()
            );
        };

        if self.try_set_layout_zbus(index)? {
            return Ok(());
        }

        command_set_layout(&self.service, index)
    }

    fn query_layout_index(&self) -> Result<usize> {
        if let Some(index) = self.try_query_layout_index_zbus()? {
            return Ok(index);
        }

        command_query_layout_index(&self.service)
    }

    fn query_layouts(&self) -> Result<Vec<Layout>> {
        if let Some(layouts) = self.layouts_cache.lock().clone() {
            return Ok(layouts);
        }

        let layouts = if let Some(layouts) = self.try_query_layouts_zbus()? {
            layouts
        } else {
            command_query_layouts(&self.service)?
        };

        *self.layouts_cache.lock() = Some(layouts.clone());
        Ok(layouts)
    }

    fn try_query_layout_index_zbus(&self) -> Result<Option<usize>> {
        let Some(proxy) = self.proxy()? else {
            return Ok(None);
        };

        let index: u32 = proxy
            .call("getLayout", &())
            .context("failed to call KDE getLayout over DBus")?;
        Ok(Some(index as usize))
    }

    fn try_query_layouts_zbus(&self) -> Result<Option<Vec<Layout>>> {
        let Some(proxy) = self.proxy()? else {
            return Ok(None);
        };

        let layouts: Vec<(String, String, String)> = proxy
            .call("getLayoutsList", &())
            .context("failed to call KDE getLayoutsList over DBus")?;
        let parsed: Vec<_> = layouts
            .into_iter()
            .filter_map(|(code, _, _)| parse_layout_code(&code))
            .collect();

        if parsed.is_empty() {
            bail!("KDE DBus returned no supported layouts");
        }

        Ok(Some(parsed))
    }

    fn try_set_layout_zbus(&self, index: usize) -> Result<bool> {
        let Some(proxy) = self.proxy()? else {
            return Ok(false);
        };

        let result: bool = proxy
            .call("setLayout", &(index as u32))
            .context("failed to call KDE setLayout over DBus")?;
        if !result {
            bail!("KDE DBus setLayout returned false");
        }
        Ok(true)
    }

    fn proxy(&self) -> Result<Option<Proxy<'_>>> {
        let Some(connection) = &self.connection else {
            return Ok(None);
        };

        let proxy = Proxy::new(connection, self.service.as_str(), KDE_PATH, KDE_INTERFACE)
            .context("failed to create KDE keyboard DBus proxy")?;
        Ok(Some(proxy))
    }
}

fn command_query_layout_index(service: &str) -> Result<usize> {
    if crate::command_exists("qdbus6") {
        let output = Command::new("qdbus6")
            .args([service, KDE_PATH, "getLayout"])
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
            service,
            "--object-path",
            KDE_PATH,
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

fn command_query_layouts(service: &str) -> Result<Vec<Layout>> {
    if crate::command_exists("qdbus6") {
        let output = Command::new("qdbus6")
            .args(["--literal", service, KDE_PATH, "getLayoutsList"])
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
            service,
            "--object-path",
            KDE_PATH,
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

fn command_set_layout(service: &str, index: usize) -> Result<()> {
    if crate::command_exists("qdbus6") {
        let output = Command::new("qdbus6")
            .args([service, KDE_PATH, "setLayout", &index.to_string()])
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
            service,
            "--object-path",
            KDE_PATH,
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
