use myswitcher_core::FieldKind;
use serde::{Deserialize, Serialize};

use crate::{
    capabilities::{detect_session_type, SessionType},
    x11::query_active_window_identity,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveWindowContext {
    pub app_name: Option<String>,
    pub window_class: Option<String>,
    pub field_kind: FieldKind,
}

pub fn capture_active_window_context() -> Option<ActiveWindowContext> {
    match detect_session_type() {
        SessionType::X11 => query_active_window_identity()
            .ok()
            .flatten()
            .map(|identity| {
                let field_kind =
                    infer_field_kind(identity.instance.as_deref(), identity.class.as_deref());

                ActiveWindowContext {
                    app_name: identity.instance.or_else(|| identity.class.clone()),
                    window_class: identity.class,
                    field_kind,
                }
            }),
        _ => None,
    }
}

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

fn matches_known_app(combined: &str, hints: &[&str]) -> bool {
    hints.iter().any(|hint| combined.contains(hint))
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
    "nvim",
    "neovide",
    "pycharm",
    "rustrover",
    "sublime",
    "vim",
    "webstorm",
    "zed",
];

const SEARCH_HINTS: &[&str] = &["krunner", "rofi", "ulauncher", "wofi"];

#[cfg(test)]
mod tests {
    use super::infer_field_kind;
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
}
