use myswitcher_core::FieldKind;
use serde::{Deserialize, Serialize};

use crate::{
    capabilities::{detect_session_type, SessionType},
    x11::{cached_active_window_context, query_active_window_identity, X11WindowIdentity},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveWindowContext {
    pub app_name: Option<String>,
    pub window_class: Option<String>,
    pub field_kind: FieldKind,
    /// Заголовок окна (Wayland). Только diagnostics/логи: в классификацию
    /// полей и матчитинг профилей не подаётся — заголовок меняется с
    /// содержимым (вкладка «vim — YouTube» в браузере делала бы браузер
    /// редактором).
    #[serde(default)]
    pub title: Option<String>,
}

pub fn capture_active_window_context() -> Option<ActiveWindowContext> {
    match detect_session_type() {
        SessionType::X11 => capture_x11_window_context(
            cached_active_window_context(),
            query_active_window_identity,
        ),
        // H11 / D5: KDE Wayland — активное окно из кэша watcher'а. app_id — и
        // app_name, и window_class (X11-аналог класса приложения): `app_profiles`
        // и `backend.excluded_window_classes` матчатся по нему, а не по
        // заголовку. Классификация полей — только по app_id. Нет watcher'а/данных
        // — None, как раньше.
        SessionType::Wayland => crate::wayland_window::wayland_active_window()
            .map(|identity| wayland_window_context(&identity.app_id, &identity.title)),
        _ => None,
    }
}

/// F14: X11-путь захвата контекста окна. Если watcher фокуса уже наполнил
/// кэш — он читается без открытия нового X-соединения (горячий путь каждого
/// токена и конвертации выделения). Пустой кэш (риск 2: layout-only X11-путь
/// без watcher'а, старт до первого события, окно без WM_CLASS) ведёт себя как
/// до F14 — fallback на прямое чтение `query_active_window_identity`;
/// ошибка чтения даёт None, протухшая идентичность не подаётся.
fn capture_x11_window_context(
    cached: Option<ActiveWindowContext>,
    fallback: impl FnOnce() -> anyhow::Result<Option<X11WindowIdentity>>,
) -> Option<ActiveWindowContext> {
    if let Some(context) = cached {
        return Some(context);
    }
    fallback()
        .ok()
        .flatten()
        .map(|identity| x11_window_context(&identity))
}

/// F14: контекст X11-окна из WM_CLASS (маппинг прежнего capture-пути):
/// app_name — instance с fallback на class, field_kind — по instance/class,
/// заголовок на X11 не читается.
pub(crate) fn x11_window_context(identity: &X11WindowIdentity) -> ActiveWindowContext {
    let field_kind = infer_field_kind(identity.instance.as_deref(), identity.class.as_deref());
    ActiveWindowContext {
        app_name: identity.instance.clone().or_else(|| identity.class.clone()),
        window_class: identity.class.clone(),
        field_kind,
        title: None,
    }
}

/// D5: контекст Wayland-окна из кэша watcher'а — app_id есть и app_name, и
/// window_class; заголовок хранится отдельно.
pub(crate) fn wayland_window_context(app_id: &str, title: &str) -> ActiveWindowContext {
    ActiveWindowContext {
        app_name: Some(app_id.to_string()),
        window_class: Some(app_id.to_string()),
        field_kind: infer_field_kind(Some(app_id), None),
        title: Some(title.to_string()),
    }
}

/// Класс поля по идентификаторам приложения (WM_CLASS instance/class на X11,
/// app_id на Wayland). В оба аргумента допустимо передавать только
/// идентификаторы приложения — не заголовок окна.
pub fn infer_field_kind(app_name: Option<&str>, window_class: Option<&str>) -> FieldKind {
    let app_name = app_name.unwrap_or_default().to_ascii_lowercase();
    let window_class = window_class.unwrap_or_default().to_ascii_lowercase();
    let combined = format!("{app_name} {window_class}");

    if matches_known_app(&combined, TERMINAL_HINTS) {
        return FieldKind::Terminal;
    }

    if matches_known_app(&combined, EDITOR_HINTS) {
        return FieldKind::CodeEditor;
    }

    if matches_known_app(&combined, SEARCH_HINTS) {
        return FieldKind::Search;
    }

    FieldKind::Normal
}

/// Идентификаторы приложения матчим по границам токенов: разделители
/// (`.`, `-`, `_`, `:`) в app_id/WM_CLASS равнозначны пробелу. Подстрочный
/// матч по всей строке давал ложные срабатывания на app_id вида «zcode»
/// (содержит «code» → редактор → авто выключено в самом приложении).
fn matches_known_app(combined: &str, hints: &[&str]) -> bool {
    let haystack = tokenized(combined);
    hints.iter().any(|hint| haystack.contains(&tokenized(hint)))
}

fn tokenized(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push(' ');
    out.extend(value.chars().map(|character| {
        if matches!(character, '.' | '-' | '_' | ':' | ' ') {
            ' '
        } else {
            character
        }
    }));
    out.push(' ');
    out
}

const TERMINAL_HINTS: &[&str] = &[
    "alacritty",
    "foot",
    "gnome-terminal",
    "kitty",
    "konsole",
    "lxterminal",
    "tabby",
    "terminator",
    "tilix",
    "wezterm",
    "xfce4-terminal",
    "xterm",
    // Класс xterm в локали UTF-8 (uxterm).
    "uxterm",
];

const EDITOR_HINTS: &[&str] = &[
    "android-studio",
    "clion",
    "code",
    "codium",
    "cursor",
    "emacs",
    "geany",
    "goland",
    "idea",
    "jetbrains",
    "kate",
    "micro",
    "nvim",
    "neovide",
    "pycharm",
    "rustrover",
    "sublime",
    "vim",
    // GVim: отдельный токен, подстрочным матчем больше не ловится.
    "gvim",
    "webstorm",
    "zed",
];

const SEARCH_HINTS: &[&str] = &["krunner", "rofi", "ulauncher", "wofi"];

#[cfg(test)]
mod tests {
    use super::{
        capture_x11_window_context, infer_field_kind, x11_window_context, X11WindowIdentity,
    };
    use myswitcher_core::FieldKind;

    #[test]
    fn classifies_terminal_classes() {
        assert_eq!(
            infer_field_kind(Some("kitty"), Some("kitty")),
            FieldKind::Terminal
        );
        assert_eq!(
            infer_field_kind(Some("org.kde.konsole"), Some("konsole")),
            FieldKind::Terminal
        );
    }

    #[test]
    fn classifies_editor_classes() {
        assert_eq!(
            infer_field_kind(Some("code"), Some("Code")),
            FieldKind::CodeEditor
        );
        assert_eq!(
            infer_field_kind(Some("jetbrains-rustrover"), Some("jetbrains-rustrover")),
            FieldKind::CodeEditor
        );
    }

    #[test]
    fn classifies_search_launchers() {
        assert_eq!(
            infer_field_kind(Some("krunner"), Some("krunner")),
            FieldKind::Search
        );
    }

    /// Подстрочный матч по app_id выключал авто в «zcode» (содержит
    /// «code»). Идентификаторы матчатся только по целым токенам.
    #[test]
    fn hints_match_whole_tokens_only() {
        assert_eq!(infer_field_kind(Some("zcode"), None), FieldKind::Normal);
        assert_eq!(
            infer_field_kind(Some("code"), Some("Code")),
            FieldKind::CodeEditor
        );
        assert_eq!(
            infer_field_kind(Some("Code - OSS"), None),
            FieldKind::CodeEditor
        );
        assert_eq!(
            infer_field_kind(Some("org.gnome.Terminal"), None),
            FieldKind::Terminal
        );
        assert_eq!(
            infer_field_kind(Some("gnome-terminal-server"), None),
            FieldKind::Terminal
        );
        assert_eq!(infer_field_kind(Some("gvim"), None), FieldKind::CodeEditor);
        assert_eq!(infer_field_kind(Some("UXTerm"), None), FieldKind::Terminal);
        assert_eq!(
            infer_field_kind(Some("dev.zed.Zed"), None),
            FieldKind::CodeEditor
        );
        assert_eq!(
            infer_field_kind(Some("jetbrains-idea"), None),
            FieldKind::CodeEditor
        );
    }

    /// F14: горячий путь X11 читает готовый кэш watcher'а и НЕ открывает
    /// новое X-соединение (fallback-замыкание здесь — «соединение» — обязано
    /// не вызываться вовсе).
    #[test]
    fn f14_capture_reads_cache_without_connect() {
        let identity = X11WindowIdentity {
            instance: Some("kitty".to_string()),
            class: Some("kitty".to_string()),
        };
        let cached = x11_window_context(&identity);
        assert_eq!(cached.field_kind, FieldKind::Terminal);

        let captured = capture_x11_window_context(Some(cached.clone()), || {
            panic!("X11 capture must not connect when watcher cache has identity")
        });
        assert_eq!(captured, Some(cached));
    }

    #[test]
    fn wayland_identity_classifies_by_app_id_only() {
        // Раньше заголовок передавался как window_class: вкладка браузера
        // «… vim …» выключала авто в браузере.
        let browser = super::wayland_window_context("firefox", "How to exit vim - YouTube");
        assert_eq!(browser.field_kind, FieldKind::Normal);
        assert_eq!(browser.app_name.as_deref(), Some("firefox"));
        assert_eq!(browser.window_class.as_deref(), Some("firefox"));
        assert_eq!(browser.title.as_deref(), Some("How to exit vim - YouTube"));
        assert_eq!(
            infer_field_kind(Some("firefox"), Some("How to exit vim - YouTube")),
            FieldKind::CodeEditor,
            "title fed as window_class is the defect being guarded against"
        );

        let editor = super::wayland_window_context("org.kde.kate", "~");
        assert_eq!(editor.field_kind, FieldKind::CodeEditor);
        assert_eq!(
            super::wayland_window_context("org.kde.konsole", "max: ~").field_kind,
            FieldKind::Terminal
        );
        assert_eq!(
            super::wayland_window_context("", "").field_kind,
            FieldKind::Normal
        );
    }
}
