use std::{fmt, sync::Arc, time::Duration};

use myswitcher_core::Layout;
use myswitcher_platform::LayoutController;
use parking_lot::Mutex;

use crate::app::DaemonApp;
use crate::interactive::RuntimeState;

/// TTL кэша раскладки горячего пути. На каждое нажатие
/// буквы `current_layout()` больше не вызывается: DBus roundtrip на KDE,
/// 2 спавна gsettings на GNOME, спавн swaymsg/hyprctl на Wayland —
/// раскладка читается из кэша не дольше этого интервала после реального
/// опроса.
pub(crate) const LAYOUT_CACHE_TTL: Duration = Duration::from_millis(200);

/// Ошибка опроса раскладки бэкендом: имя бэкенда + текст исходной ошибки.
/// Fallback-раскладка ошибкой НЕ является: раньше подстановка
/// `active_layout` при неудаче кэшировала неподтверждённую раскладку как
/// результат опроса и писала её в `active_layout`, отравляя TTL-кэш.
#[derive(Debug)]
pub(crate) struct LayoutError {
    backend: String,
    message: String,
}

impl LayoutError {
    pub(crate) fn new(backend: &str, error: &anyhow::Error) -> Self {
        Self {
            backend: backend.to_string(),
            message: format!("{error:#}"),
        }
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "layout poll failed on backend {}: {}",
            self.backend, self.message
        )
    }
}

impl std::error::Error for LayoutError {}

/// T3 (a): режим опроса раскладки для [`sync_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutPollMode {
    /// Кэш, если свежий (TTL [`LAYOUT_CACHE_TTL`]); внешний вызов — только
    /// по истечении TTL или при пустом кэше. Путь букв.
    Cached,
    /// Гарантированный внешний вызов `current_layout()` с обновлением кэша,
    /// даже при свежем кэше. Точки, где раскладка критична для решения:
    /// перед принятием решения о Replace (ветка границы).
    Force,
}

/// Синхронизация раскладки с бэкенда. `Err` — опрос не состоялся: кэш и
/// `active_layout` при этом НЕ трогаются (неподтверждённая раскладка никогда
/// не пишется как факт); политику при ошибке выбирает место вызова
/// (граница — abort с сохранением токена, середина токена — сброс токена,
/// layout-only бэкенд — только отчёт в last_error).
pub(crate) fn sync_layout(
    state: &mut RuntimeState,
    layout_controller: &mut dyn LayoutController,
    app: &Arc<Mutex<DaemonApp>>,
    mode: LayoutPollMode,
) -> Result<Layout, LayoutError> {
    // T3 (a): свежий TTL-кэш отвечает без внешнего вызова и без мьютекса
    // DaemonApp.
    if mode == LayoutPollMode::Cached {
        if let Some(layout) = state.fresh_cached_layout() {
            return Ok(layout);
        }
    }

    // Backend call WITHOUT holding the app mutex (deadlock avoidance, как и
    // раньше); fallback при неудаче не подставляется никогда.
    let current_layout = layout_controller
        .current_layout()
        .map_err(|error| LayoutError::new(layout_controller.backend_name(), &error))?;

    // T3 (a): результат реального опроса обновляет TTL-кэш и active_layout.
    state.refresh_layout_cache(current_layout.clone());
    // M18: запись active_layout и runtime_dirty — только при РЕАЛЬНОМ
    // изменении: каждый опрос (в т.ч. TTL-горячий путь букв) иначе дёргал бы
    // dirty-флаг и провоцировал лишние flush'и сателлитов.
    {
        let mut guard = app.lock();
        if guard.active_layout != current_layout {
            guard.switch_layout_state(current_layout.clone());
        }
    }

    Ok(current_layout)
}
