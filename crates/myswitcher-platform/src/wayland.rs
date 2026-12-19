use std::env;

use anyhow::{anyhow, Result};
use myswitcher_core::Layout;

use crate::capabilities::{detect_wayland_flavor, WaylandFlavor};
use crate::layout::LayoutController;
use crate::{layout_from_name_tokens, layout_name_matches, run_layout_command_shared};

/// Разбор имени раскладки вида "English (US)"/"Russian" в наш Layout.
/// Q10: путь статуса использует тот же токенный матчер [`layout_name_matches`],
/// что и путь переключения, а не подстроку `contains("ru")`: "Belarusian"
/// больше не классифицируется как Ru, а незнакомое имя ("German") не
/// проваливается молча в EnUs — возвращается ошибка.
fn layout_from_name(name: &str) -> Result<Layout> {
    layout_from_name_tokens(name).ok_or_else(|| {
        anyhow!("could not classify layout name '{name}' from compositor output")
    })
}

pub enum WaylandBackend {
    Kde,
    Sway,
    Hyprland,
    Unsupported,
}

pub fn detect_wayland_backend() -> WaylandBackend {
    match detect_wayland_flavor() {
        Some(WaylandFlavor::Kde) => WaylandBackend::Kde,
        Some(WaylandFlavor::Sway) => WaylandBackend::Sway,
        Some(WaylandFlavor::Hyprland) => WaylandBackend::Hyprland,
        _ => {
            if env::var_os("SWAYSOCK").is_some() {
                WaylandBackend::Sway
            } else if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
                WaylandBackend::Hyprland
            } else {
                WaylandBackend::Unsupported
            }
        }
    }
}

pub struct WaylandLayoutController {
    backend: WaylandBackend,
}

impl Default for WaylandLayoutController {
    fn default() -> Self {
        Self {
            backend: detect_wayland_backend(),
        }
    }
}

impl LayoutController for WaylandLayoutController {
    fn backend_name(&self) -> &'static str {
        match self.backend {
            WaylandBackend::Kde => "kde-wayland-degraded",
            WaylandBackend::Sway => "sway",
            WaylandBackend::Hyprland => "hyprland",
            WaylandBackend::Unsupported => "wayland-unsupported",
        }
    }

    fn current_layout(&self) -> Result<Layout> {
        match self.backend {
            WaylandBackend::Sway => query_sway_layout(),
            WaylandBackend::Hyprland => query_hyprland_layout(),
            _ => Err(anyhow!(
                "generic Wayland layout query is not implemented; use compositor-specific support or KDE DBus"
            )),
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        // F1: индекс целевой раскладки НЕ зашит (0/1): порядок групп у
        // композитора задаётся конфигом пользователя, и хардкод при
        // нестандартном порядке молча переключал не туда. Индекс разрешает
        // [`resolve_layout_index`] по списку того же вывода, что читает
        // статус-путь; не нашлась — Err, никакого fallback на 0/1.
        let output = match self.backend {
            WaylandBackend::Kde => {
                return Err(anyhow!(
                    "KDE Wayland should use the dedicated KDE DBus controller instead of generic Wayland commands"
                ))
            }
            WaylandBackend::Sway => {
                let names = sway_layout_names()?;
                let index = resolve_layout_index(&layout, &names)?.to_string();
                run_layout_command_shared(
                    &[
                        "swaymsg",
                        "input",
                        "type:keyboard",
                        "xkb_switch_layout",
                        &index,
                    ],
                    "failed to run swaymsg xkb_switch_layout",
                )?
            }
            WaylandBackend::Hyprland => {
                let names = hyprland_layout_names()?;
                let index = resolve_layout_index(&layout, &names)?.to_string();
                run_layout_command_shared(
                    &["hyprctl", "switchxkblayout", "current", &index],
                    "failed to run hyprctl switchxkblayout",
                )?
            }
            WaylandBackend::Unsupported => {
                return Err(anyhow!(
                    "this compositor is not supported by the command-based Wayland adapter"
                ))
            }
        };

        if output.exit == Some(0) {
            Ok(())
        } else {
            Err(anyhow!("layout switch command exited with non-zero status"))
        }
    }
}

/// Q10: значение строкового JSON-поля `field` по ПОСЛЕДНЕМУ вхождению ключа
/// (последняя запись клавиатуры в списке устройств композитора).
fn last_quoted_field_value<'a>(stdout: &'a str, field: &str) -> Option<&'a str> {
    let key = format!("\"{field}\"");
    let pos = stdout.rfind(&key)?;
    let after_key = &stdout[pos + key.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let value = after_colon.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(&value[..end])
}

/// Q10: чистое извлечение активной раскладки из `swaymsg -t get_inputs`.
/// Берётся ПОСЛЕДНЕЕ вхождение `xkb_active_layout_name`: в выводе может быть
/// несколько устройств ввода, актуальна последняя запись клавиатуры.
fn parse_sway_layout(stdout: &str) -> Result<Layout> {
    match last_quoted_field_value(stdout, "xkb_active_layout_name") {
        Some(name) => layout_from_name(name),
        None => Err(anyhow!(
            "could not determine active layout from swaymsg output"
        )),
    }
}

fn query_sway_layout() -> Result<Layout> {
    let output = run_layout_command_shared(
        &["swaymsg", "-t", "get_inputs"],
        "failed to run swaymsg get inputs",
    )?;

    if output.exit != Some(0) {
        return Err(anyhow!("swaymsg exited with non-zero status"));
    }

    parse_sway_layout(&output.stdout)
}

/// Q10: чистое извлечение активной раскладки из `hyprctl devices -j`.
/// Берётся ПОСЛЕДНЕЕ вхождение `active_keymap`: в массиве `keyboards`
/// несколько клавиатур, актуальна последняя запись.
fn parse_hyprland_layout(stdout: &str) -> Result<Layout> {
    match last_quoted_field_value(stdout, "active_keymap") {
        Some(name) => layout_from_name(name),
        None => Err(anyhow!(
            "could not determine active layout from hyprctl devices output"
        )),
    }
}

fn query_hyprland_layout() -> Result<Layout> {
    let output = run_layout_command_shared(
        &["hyprctl", "devices", "-j"],
        "failed to run hyprctl devices",
    )?;

    if output.exit != Some(0) {
        return Err(anyhow!("hyprctl exited with non-zero status"));
    }

    parse_hyprland_layout(&output.stdout)
}

/// F1: чистая функция разрешения индекса целевой раскладки в списке
/// композитора. Не нашлась — Err с именем раскладки и самим списком;
/// зашитого индекса по умолчанию не существует.
fn resolve_layout_index(layout: &Layout, names: &[String]) -> Result<usize> {
    names
        .iter()
        .position(|name| layout_name_matches(layout, name))
        .ok_or_else(|| {
            anyhow!(
                "layout {} not found in compositor layout list {names:?}",
                layout.as_code()
            )
        })
}

/// Строки JSON-массива, являющегося значением ключа: `"key": ["us", "ru"]`
/// → ["us", "ru"]. Массив якорится за ключом: между `"key"` и `[`
/// допустимы только пробелы и одно `:` — иначе первым `[` в документе
/// недостаётся чужой массив (у Hyprland в comma-string форме значения
/// `layout` следующим массивом идёт, например, `mice`, и его строки
/// ошибочно принимались за список раскладок).
fn quoted_strings_after(stdout: &str, key: &str) -> Vec<String> {
    let Some(key_pos) = stdout.find(&format!("\"{key}\"")) else {
        return Vec::new();
    };
    let rest = &stdout[key_pos + key.len() + 2..];
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix(':') {
        Some(after_colon) => after_colon.trim_start(),
        None => return Vec::new(),
    };
    let Some(inside_and_after) = rest.strip_prefix('[') else {
        return Vec::new();
    };
    let Some(close) = inside_and_after.find(']') else {
        return Vec::new();
    };
    let inside = &inside_and_after[..close];
    let mut names = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    for ch in inside.chars() {
        match ch {
            '"' => {
                if in_string {
                    names.push(std::mem::take(&mut current));
                }
                in_string = !in_string;
            }
            _ if in_string => current.push(ch),
            _ => {}
        }
    }
    names
}

/// F1: список раскладок sway — то же поле `xkb_layout_names` того же
/// `swaymsg -t get_inputs`, что читает статус-путь (первое устройство;
/// `xkb_switch_layout` применяется ко всем клавиатурам одним индексом).
fn sway_layout_names() -> Result<Vec<String>> {
    let output = run_layout_command_shared(
        &["swaymsg", "-t", "get_inputs"],
        "failed to run swaymsg get inputs",
    )?;
    if output.exit != Some(0) {
        return Err(anyhow!("swaymsg exited with non-zero status"));
    }
    let names = quoted_strings_after(&output.stdout, "xkb_layout_names");
    if names.is_empty() {
        return Err(anyhow!(
            "could not determine sway layout list from swaymsg output"
        ));
    }
    Ok(names)
}

/// F1: разбор списка раскладок Hyprland из `hyprctl devices -j`: поле
/// `layouts`/`layout` клавиатуры — массив имён либо строка через запятую
/// (формат зависит от версии Hyprland; обе разбираются).
fn parse_hyprland_layout_names(stdout: &str) -> Vec<String> {
    for key in ["layouts", "layout"] {
        let names = quoted_strings_after(stdout, key);
        if !names.is_empty() {
            return names;
        }
        if let Some(pos) = stdout.find(&format!("\"{key}\"")) {
            // Строковое значение — после `:` (первая кавычка после — открывающая).
            let after = &stdout[pos..];
            let after_colon = after.find(':').map(|colon| &after[colon..]).unwrap_or(after);
            if let Some(start) = after_colon.find('"') {
                let after = after_colon;
                let after_start = &after[start + 1..];
                if let Some(end) = after_start.find('"') {
                    let joined = &after_start[..end];
                    let names: Vec<String> = joined
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|part| !part.is_empty())
                        .collect();
                    if !names.is_empty() {
                        return names;
                    }
                }
            }
        }
    }
    Vec::new()
}

/// F1: список раскладок Hyprland — из того же `hyprctl devices -j`, что
/// читает статус-путь.
fn hyprland_layout_names() -> Result<Vec<String>> {
    let output = run_layout_command_shared(
        &["hyprctl", "devices", "-j"],
        "failed to run hyprctl devices",
    )?;
    if output.exit != Some(0) {
        return Err(anyhow!("hyprctl exited with non-zero status"));
    }
    let names = parse_hyprland_layout_names(&output.stdout);
    if names.is_empty() {
        return Err(anyhow!(
            "could not determine Hyprland layout list from hyprctl output"
        ));
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::{
        layout_from_name, layout_name_matches, parse_hyprland_layout,
        parse_hyprland_layout_names, parse_sway_layout, quoted_strings_after,
        resolve_layout_index,
    };
    use myswitcher_core::Layout;

    #[test]
    fn wayland_status_belarusian_not_ru() {
        // Q10: подстрочный contains("ru") ошибочно относил "Belarusian" к Ru.
        let result = layout_from_name("Belarusian");
        assert!(
            !matches!(result, Ok(Layout::Ru)),
            "Belarusian must not classify as Ru: {result:?}"
        );
        assert!(
            result.is_err(),
            "unknown layout name must error, not default to EnUs"
        );
        // "German" больше не проваливается молча в EnUs.
        assert!(layout_from_name("German").is_err());
        // Токенный матчер по-прежнему распознаёт реальные имена и коды.
        assert_eq!(layout_from_name("English (US)").unwrap(), Layout::EnUs);
        assert_eq!(layout_from_name("Russian").unwrap(), Layout::Ru);
        assert_eq!(layout_from_name("us").unwrap(), Layout::EnUs);
        assert_eq!(layout_from_name("ru").unwrap(), Layout::Ru);
    }

    #[test]
    fn sway_and_hyprland_status_parse_use_last_occurrence() {
        // Q10: при нескольких устройствах ввода берётся ПОСЛЕДНЯЯ запись
        // клавиатуры (последнее вхождение поля), а не первая.
        let sway = r#"{"inputs":[{"xkb_active_layout_name":"English (US)"},{"xkb_active_layout_name":"Russian"}]}"#;
        assert_eq!(parse_sway_layout(sway).unwrap(), Layout::Ru);
        let hyprland = r#"{"keyboards":[{"name":"k1","active_keymap":"English (US)"},{"name":"k2","active_keymap":"Russian"}]}"#;
        assert_eq!(parse_hyprland_layout(hyprland).unwrap(), Layout::Ru);
        // Одиночная запись по-прежнему разбирается (кавычки ключа и ": ").
        let single = r#"{"xkb_active_layout_name":"English (US)"}"#;
        assert_eq!(parse_sway_layout(single).unwrap(), Layout::EnUs);
    }

    #[test]
    fn resolve_layout_index_follows_compositor_order() {
        // F1: обратный порядок (ru первым) — индексы обязаны следовать
        // списку композитора, а не зашитой паре 0/1.
        let names = vec!["ru".to_string(), "us".to_string()];
        assert_eq!(resolve_layout_index(&Layout::EnUs, &names).unwrap(), 1);
        assert_eq!(resolve_layout_index(&Layout::Ru, &names).unwrap(), 0);
    }

    #[test]
    fn resolve_layout_index_matches_full_names_case_insensitively() {
        // Hyprland отдаёт полные имена ("English (US)"), sway — коды.
        let names = vec!["Russian".to_string(), "English (US)".to_string()];
        assert_eq!(resolve_layout_index(&Layout::EnUs, &names).unwrap(), 1);
        assert_eq!(resolve_layout_index(&Layout::Ru, &names).unwrap(), 0);
        assert!(layout_name_matches(&Layout::EnUs, "ENGLISH (US)"));
        assert!(layout_name_matches(&Layout::Ru, "RU"));
        assert!(!layout_name_matches(&Layout::Ru, "English (US)"));
    }

    #[test]
    fn resolve_layout_index_errors_instead_of_defaulting() {
        // F1: неизвестная в списке раскладка — Err с именем и списком,
        // никакого молчаливого индекса 0.
        let names = vec!["us".to_string(), "de".to_string()];
        let error = resolve_layout_index(&Layout::Ru, &names).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("ru") && message.contains("de"),
            "error must name the layout and the list: {message}"
        );
        // Other матчится только своим точным кодом.
        assert_eq!(
            resolve_layout_index(&Layout::Other("de".to_string()), &names).unwrap(),
            1
        );
        assert!(
            resolve_layout_index(&Layout::Other("fr".to_string()), &names).is_err(),
            "unknown Other layout must error, not default"
        );
    }

    #[test]
    fn sway_layout_names_parse_xkb_layout_names_array() {
        // F1: поле статуса sway (`xkb_layout_names`) — порядок как в JSON.
        let stdout = r#"{"identifier":"1:1:AT","xkb_active_layout_name":"English (US)","xkb_layout_names":["us","ru"]}"#;
        assert_eq!(
            quoted_strings_after(stdout, "xkb_layout_names"),
            vec!["us".to_string(), "ru".to_string()]
        );
    }

    #[test]
    fn hyprland_layout_names_parse_array_and_comma_string() {
        // F1: обе формы поля Hyprland (массив и строка через запятую).
        let array = r#"{"name":"at-translated","layouts":["English (US)","Russian"]}"#;
        assert_eq!(
            parse_hyprland_layout_names(array),
            vec!["English (US)".to_string(), "Russian".to_string()]
        );
        let joined = r#"{"name":"at-translated","layout":"us,ru"}"#;
        assert_eq!(
            parse_hyprland_layout_names(joined),
            vec!["us".to_string(), "ru".to_string()]
        );
        assert!(parse_hyprland_layout_names("{}").is_empty());
    }

    #[test]
    fn hyprland_comma_layout_not_hijacked_by_following_array() {
        // Регрессия: строковое "layout":"us,ru" НЕ должно перехватываться
        // следующим массивом документа ("mice"): раньше quoted_strings_after
        // брал первый `[` после ключа и возвращал строки мыши как раскладки.
        let doc = r#"{"keyboards":[{"name":"at-translated","layout":"us,ru","active_keymap":"English (US)"}],"mice":[{"name":"logitech-usb-receiver-mouse","defaultSpeed":0.0}],"tablets":[]}"#;
        assert_eq!(
            parse_hyprland_layout_names(doc),
            vec!["us".to_string(), "ru".to_string()]
        );
        // И строковое значение ключа вообще не массив:
        assert!(quoted_strings_after(doc, "layout").is_empty());
        assert!(quoted_strings_after(doc, "active_keymap").is_empty());
        // Массивное поле рядом по-прежнему читается по своему ключу.
        let doc_array = r#"{"layouts":["us","ru"],"mice":[{"name":"m"}]}"#;
        assert_eq!(
            parse_hyprland_layout_names(doc_array),
            vec!["us".to_string(), "ru".to_string()]
        );
    }
}
