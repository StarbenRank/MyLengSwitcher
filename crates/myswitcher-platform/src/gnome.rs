use anyhow::{anyhow, bail, Context, Result};
use myswitcher_core::Layout;

use crate::layout::LayoutController;
use crate::{layout_from_exact_code, run_layout_command_shared};
use crate::proc_command::ProcOutput;

/// D22: gsettings при ненулевом коде возврата может оставить в stdout мусор
/// или пустоту; разбирать такой вывод нельзя. Проверка повторяет контракт
/// `switch_to` (`exit == Some(0)`) и возвращает понятную ошибку.
fn checked_gsettings_stdout(output: ProcOutput, operation: &str) -> Result<String> {
    if output.exit != Some(0) {
        bail!(
            "gsettings {operation} завершился с ненулевым кодом возврата ({:?}); вывод не разбирается",
            output.exit
        );
    }
    Ok(output.stdout)
}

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

    fn fetch_sources_output(&self) -> Result<String> {
        let sources_output = run_layout_command_shared(
            &[
                "gsettings",
                "get",
                "org.gnome.desktop.input-sources",
                "sources",
            ],
            "failed to run gsettings get input sources",
        )?;
        checked_gsettings_stdout(sources_output, "get input-sources sources")
    }
}

impl LayoutController for GnomeLayoutController {
    fn backend_name(&self) -> &'static str {
        "gnome-gsettings"
    }

    fn current_layout(&self) -> Result<Layout> {
        let output = run_layout_command_shared(
            &[
                "gsettings",
                "get",
                "org.gnome.desktop.input-sources",
                "current",
            ],
            "failed to run gsettings get current input source",
        )?;
        let current_stdout = checked_gsettings_stdout(output, "get input-sources current")?;
        let current_index = parse_current_index(&current_stdout)
            .context("failed to parse current input source index")?;

        let sources_stdout = self.fetch_sources_output()?;
        let layout_code = parse_gnome_sources(&sources_stdout, current_index as usize)
            .ok_or_else(|| anyhow!("failed to parse layout from gnome sources"))?;
        layout_from_code(&layout_code)
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        // Индекс целевой раскладки определяется по фактическому списку
        // sources, а не константами: порядок раскладок в GNOME настраивается
        // пользователем ([('xkb','ru'),('xkb','us')] — легитимный порядок).
        let sources_stdout = self.fetch_sources_output()?;
        let target_index = index_for_layout(&sources_stdout, &layout).ok_or_else(|| {
            anyhow!(
                "layout {} is not configured in GNOME input sources",
                layout.as_code()
            )
        })? as u32;
        let target_index_str = target_index.to_string();
        let output = run_layout_command_shared(
            &[
                "gsettings",
                "set",
                "org.gnome.desktop.input-sources",
                "current",
                &target_index_str,
            ],
            "failed to run gsettings set current input source",
        )?;
        if output.exit == Some(0) {
            Ok(())
        } else {
            Err(anyhow!("gsettings set exited with non-zero status"))
        }
    }
}

/// Парсит вывод `gsettings get ... current`: gsettings печатает значение с
/// префиксом типа — `"uint32 1"` — поэтому парсится конечный токен; голое
/// число (`"32\n"`) тоже принимается.
fn parse_current_index(output: &str) -> Result<u32> {
    let token = output
        .split_whitespace()
        .last()
        .ok_or_else(|| anyhow!("empty gsettings current output"))?;
    token
        .parse::<u32>()
        .with_context(|| format!("failed to parse gsettings current index from '{token}'"))
}

/// Все коды раскладок из вывода `sources` в порядке GNOME.
fn parse_gnome_source_codes(output: &str) -> Vec<String> {
    let trimmed = output.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.trim().is_empty() {
        return Vec::new();
    }
    trimmed
        .split("),")
        .filter_map(|entry| {
            let cleaned = entry.trim().trim_start_matches('(').trim_end_matches(')');
            let parts: Vec<&str> = cleaned.split(',').collect();
            parts
                .last()
                .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
        })
        .collect()
}

/// Позиция раскладки в списке кодов sources (None — не сконфигурирована).
fn find_layout_index(codes: &[String], layout: &Layout) -> Option<usize> {
    codes.iter().position(|code| match layout {
        Layout::Other(expected) => code.eq_ignore_ascii_case(expected),
        supported => layout_from_code(code).ok().as_ref() == Some(supported),
    })
}

/// Индекс целевой раскладки в выводе `sources`.
fn index_for_layout(sources_output: &str, layout: &Layout) -> Option<usize> {
    find_layout_index(&parse_gnome_source_codes(sources_output), layout)
}

/// Parse gsettings output like `[('xkb', 'us'), ('xkb', 'ru')]`
fn parse_gnome_sources(output: &str, index: usize) -> Option<String> {
    parse_gnome_source_codes(output).into_iter().nth(index)
}

fn layout_from_code(code: &str) -> Result<Layout> {
    layout_from_exact_code(code).ok_or_else(|| anyhow!("unsupported layout code: {code}"))
}

#[cfg(test)]
mod tests {
    use super::{
        checked_gsettings_stdout, find_layout_index, index_for_layout, parse_current_index,
        parse_gnome_sources,
    };
    use crate::proc_command::ProcOutput;
    use myswitcher_core::Layout;

    #[test]
    fn gnome_sources_nonzero_exit_errors() {
        // D22: ненулевой код gsettings не должен приводить к разбору мусора.
        let failed = ProcOutput {
            stdout: "[('xkb', 'us'), ('xkb', 'ru')]".to_string(),
            stderr: "dconf error".to_string(),
            exit: Some(1),
            truncated: false,
        };
        let error = checked_gsettings_stdout(failed, "get input-sources sources").unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("gsettings") && message.contains("ненулев"),
            "error must explain non-zero gsettings exit: {message}"
        );
        // Ненулевой код без stdout (убит сигналом) — тоже ошибка.
        let killed = ProcOutput {
            stdout: String::new(),
            stderr: String::new(),
            exit: None,
            truncated: false,
        };
        assert!(checked_gsettings_stdout(killed, "get input-sources current").is_err());
        // Успешный код возвращает stdout как есть.
        let ok = ProcOutput {
            stdout: "[('xkb', 'us')]".to_string(),
            stderr: String::new(),
            exit: Some(0),
            truncated: false,
        };
        assert_eq!(
            checked_gsettings_stdout(ok, "get input-sources sources").unwrap(),
            "[('xkb', 'us')]"
        );
    }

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

    #[test]
    fn parses_current_index_with_gsettings_type_prefix() {
        // Реальный вывод gsettings: "uint32 1" — голый parse::<u32> падал всегда.
        assert_eq!(parse_current_index("uint32 1").unwrap(), 1);
        assert_eq!(parse_current_index("uint32 0\n").unwrap(), 0);
        assert_eq!(parse_current_index("int32 2").unwrap(), 2);
        assert_eq!(parse_current_index("uint64 3").unwrap(), 3);
        // Голое число тоже принимается.
        assert_eq!(parse_current_index("32\n").unwrap(), 32);
        assert_eq!(parse_current_index("0").unwrap(), 0);
        assert!(parse_current_index("").is_err());
        assert!(parse_current_index("uint32").is_err());
    }

    #[test]
    fn resolves_index_from_reversed_sources_list() {
        // Порядок источников задаётся пользователем: ru первым, us вторым.
        let reversed = "[('xkb', 'ru'), ('xkb', 'us')]";
        assert_eq!(index_for_layout(reversed, &Layout::Ru), Some(0));
        assert_eq!(index_for_layout(reversed, &Layout::EnUs), Some(1));

        let standard = "[('xkb', 'us'), ('xkb', 'ru')]";
        assert_eq!(index_for_layout(standard, &Layout::EnUs), Some(0));
        assert_eq!(index_for_layout(standard, &Layout::Ru), Some(1));

        // Несконфигурированная раскладка индекса не имеет — switch_to обязан
        // вернуть ошибку, а не переключать что попало.
        assert_eq!(
            index_for_layout(standard, &Layout::Other("de".into())),
            None
        );
        assert_eq!(
            find_layout_index(&["ru".to_string(), "us".to_string()], &Layout::Ru),
            Some(0)
        );
    }
}
