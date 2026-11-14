//! Selected text conversion module.
//!
//! This module provides functionality to convert selected text using
//! clipboard backend and the decision engine.

use std::thread;
use std::time::Duration;

use myswitcher_core::{Decision, DecisionContext, FieldKind, Layout};
use myswitcher_platform::{
    capture_active_window_context, get_clipboard_backend, ActiveWindowContext, ClipboardError,
    ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS,
};
use tracing::warn;

use crate::app::DaemonApp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedTextConversion {
    pub original: String,
    pub replacement: String,
    pub target_layout: Layout,
}

/// K12a (паритет Caramba paste_text_action): задержка перед восстановлением
/// старого CLIPBOARD после инжекта Ctrl+V — приложение должно успеть
/// обработать вставку и запросить содержимое буфера обмена.
const PASTE_CLIPBOARD_RESTORE_DELAY_MS: u64 = 300;

/// T3 (b), T6 (b): результат фазы записи primary selection. Подпроцесс
/// записи (`set_selection`) выполняется вне мьютекса DaemonApp; при неудаче
/// ручная коррекция в learning не пишется (T3 (f)).
///
/// CLIPBOARD здесь больше не пишется: им владеет paste-путь замены выделения
/// (K12a) — он сохраняет старый текст, записывает replacement и
/// восстанавливает старое асинхронно после вставки. Перманентная запись
/// CLIPBOARD до вставки стёрла бы сохраняемый «старый» буфер.
#[derive(Debug, Default)]
pub struct SelectionBufferOutcome {
    pub selection_error: Option<ClipboardError>,
}

impl SelectionBufferOutcome {
    /// Запись primary selection прошла — learning пишется.
    pub fn succeeded(&self) -> bool {
        self.selection_error.is_none()
    }

    /// Описание неудачи для warn/last_error.
    pub fn describe(&self) -> String {
        match &self.selection_error {
            Some(error) => format!("set_selection: {error}"),
            None => String::new(),
        }
    }
}

/// K12a: clipboard-операции paste-пути замены выделения (паритет Caramba
/// paste_text_action: сохранение CF_UNICODETEXT → SetClipboardData → Ctrl+V).
/// Шов для тестов: production ([`PlatformPasteClipboard`]) работает с реальным
/// буфером обмена, тесты подставляют детерминированную заглушку (по образцу
/// `doubleshift_selection_reader`), чтобы юнит-тесты не зависели от
/// live-буфера рабочего стола.
pub trait PasteClipboard {
    /// Сохранить старый текст CLIPBOARD и записать `replacement` вместо него.
    /// `Ok(Some(saved))` — старый текст сохранён, буфер содержит replacement;
    /// `Ok(None)` — буфер был пуст (восстанавливать нечего), replacement
    /// записан; `Err` — буфер недоступен либо чтение/запись не удались:
    /// paste-путь не начинается, замена идёт посимвольным fallback'ом.
    fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>>;

    /// Восстановить сохранённый старый текст CLIPBOARD после вставки.
    /// Вызывается в любом исходе paste-пути; production откладывает
    /// восстановление на ~300 мс (приложение должно успеть вставить).
    /// `None` — восстанавливать нечего.
    fn restore(&self, saved: Option<String>);
}

/// K12a: production-реализация — реальный буфер обмена через auto-detected
/// backend (`xclip`/`xsel`/`wl-copy`, fallback arboard).
pub struct PlatformPasteClipboard;

impl PasteClipboard for PlatformPasteClipboard {
    fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
        let backend = get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
        // Сначала сохранить старый текст: без успешного чтения буфер не
        // трогаем вовсе — иначе старое содержимое теряется безвозвратно.
        let saved = backend.get_clipboard(DEFAULT_SELECTION_TIMEOUT_MS)?;
        backend.set_clipboard(replacement)?;
        Ok((!saved.is_empty()).then_some(saved))
    }

    fn restore(&self, saved: Option<String>) {
        let Some(text) = saved else {
            return;
        };
        let spawn = thread::Builder::new()
            .name("clipboard-restore".to_string())
            .spawn(move || {
                thread::sleep(Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS));
                if let Some(backend) = get_clipboard_backend() {
                    if let Err(error) = backend.set_clipboard(&text) {
                        warn!("failed to restore clipboard after paste: {error}");
                    }
                }
            });
        if let Err(error) = spawn {
            // Поток восстановить не удалось: старый текст уже перезаписан —
            // остаётся только сообщить (replacement остаётся в буфере, как
            // было до K12a).
            warn!("failed to spawn clipboard restore thread: {error}");
        }
    }
}

/// Convert selected text using auto-detected clipboard backend.
///
/// This function:
/// 1. Gets the current selection from clipboard using auto-detected backend
/// 2. Processes it through the decision engine
/// 3. Updates learning store with user choice
/// 4. Updates statistics
/// 5. Returns the converted text
///
/// # Arguments
/// * `app` - The daemon application instance
///
/// # Returns
/// * `Ok(String)` - The converted text
/// * `Err(ClipboardError)` - If no backend available or operation failed
pub fn convert_selected_text_auto(app: &mut DaemonApp) -> ClipboardResult<String> {
    Ok(prepare_selected_text_conversion(app)?
        .map(|conversion| conversion.replacement)
        .unwrap_or_default())
}

/// Конвертация выделения целиком под уже захваченным вызывающим мьютексом
/// DaemonApp (IPC-путь `handle_request::ConvertSelection`).
///
/// Хоткей-путь (`execute_hotkey_action`) собирает те же фазы
/// ([`capture_selection_text`] → [`decide_selected_text`] →
/// [`store_selection_text`] → [`commit_selected_text_conversion`]), разнося
/// clipboard-подпроцессы (фазы 1 и 3) по сторонам мьютекса, чтобы чтение
/// выделения (до 500 мс) и запись буферов не блокировали бэкенд-цикл (T3 (b)).
pub fn prepare_selected_text_conversion(
    app: &mut DaemonApp,
) -> ClipboardResult<Option<SelectedTextConversion>> {
    let Some(selection) = capture_selection_text()? else {
        return Ok(None);
    };
    let active_window = capture_active_window_context();
    let planned = decide_selected_text(app, &selection, active_window);
    let conversion = SelectedTextConversion {
        original: selection.clone(),
        replacement: planned.replacement.clone(),
        target_layout: planned.target_layout.clone(),
    };
    let buffers =
        (planned.replacement != selection).then(|| store_selection_text(&planned.replacement));
    commit_selected_text_conversion(
        app,
        &selection,
        &planned.replacement,
        planned.target_layout,
        &planned.decision,
        buffers.as_ref(),
    );
    Ok(Some(conversion))
}

/// Фаза 1 (вне мьютекса): чтение выделения clipboard-бэкендом — внешний
/// подпроцесс (`xclip`/`xsel`/`wl-paste`, таймаут до 500 мс). `Ok(None)` —
/// выделение пустое.
pub fn capture_selection_text() -> ClipboardResult<Option<String>> {
    let backend =
        myswitcher_platform::get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
    let selection = backend.get_selection(DEFAULT_SELECTION_TIMEOUT_MS)?;
    if selection.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(selection))
}

/// Итог фазы 2: решение движка вместе с вычисленными заменой и целевой
/// раскладкой.
pub struct SelectedTextDecision {
    pub decision: Decision,
    pub replacement: String,
    pub target_layout: Layout,
}

/// Фаза 2 (под мьютексом, быстрый in-memory шаг): решение движка по
/// выделению.
pub fn decide_selected_text(
    app: &mut DaemonApp,
    selection: &str,
    active_window: Option<ActiveWindowContext>,
) -> SelectedTextDecision {
    let decision = app.process_token(
        selection,
        DecisionContext {
            active_layout: app.active_layout.clone(),
            previous_token: None,
            app_name: active_window
                .as_ref()
                .and_then(|item| item.app_name.clone()),
            window_class: active_window
                .as_ref()
                .and_then(|item| item.window_class.clone()),
            field_kind: active_window
                .map(|item| item.field_kind)
                .unwrap_or(FieldKind::Normal),
            manual: true,
            // K7: ConvertSelection НЕ форсирует смену раскладки — валидное
            // слово выделения остаётся как есть (семантика без force_relayout).
            force_relayout: false,
        },
    );
    let replacement = decision
        .replacement
        .clone()
        .unwrap_or_else(|| selection.to_string());
    let target_layout = decision
        .target_layout
        .clone()
        .unwrap_or_else(|| app.active_layout.clone());
    SelectedTextDecision {
        decision,
        replacement,
        target_layout,
    }
}

/// Фаза 3 (вне мьютекса): запись replacement в primary selection — внешний
/// подпроцесс. CLIPBOARD не пишется: им владеет paste-путь замены выделения
/// (K12a) — сохранение старого текста → запись replacement → Ctrl+V →
/// асинхронное восстановление старого; перманентная запись CLIPBOARD до
/// вставки стёрла бы сохраняемый «старый» буфер. Ошибка записи собирается
/// в отчёт; вызов не знает о DaemonApp.
pub fn store_selection_text(replacement: &str) -> SelectionBufferOutcome {
    let Some(backend) = myswitcher_platform::get_clipboard_backend() else {
        return SelectionBufferOutcome {
            selection_error: Some(ClipboardError::NotAvailable),
        };
    };
    SelectionBufferOutcome {
        selection_error: backend.set_selection(replacement).err(),
    }
}

/// Фаза 4 (под мьютексом, быстрый шаг): learning и статистика конвертации.
/// Ручная коррекция пишется в learning только при успешной записи primary
/// selection (T3 (f)); при неудаче — warn и `last_error`, статистика и
/// dirty-флаг обновляются в любом случае. `buffers: None` — selection не
/// трогали (замена совпала с исходником).
pub fn commit_selected_text_conversion(
    app: &mut DaemonApp,
    selection: &str,
    replacement: &str,
    target_layout: Layout,
    decision: &Decision,
    buffers: Option<&SelectionBufferOutcome>,
) {
    match buffers {
        Some(outcome) if outcome.succeeded() => {
            app.observe_manual_correction(selection, replacement, target_layout.clone(), decision);
        }
        Some(outcome) => {
            let describe = outcome.describe();
            warn!("failed to store converted selection in clipboard buffers: {describe}");
            app.last_error = Some(format!("clipboard buffer write failed: {describe}"));
        }
        None => {}
    }
    app.stats.record_selected_text_conversion();
    app.mark_runtime_dirty();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_selected_text_auto_signature() {
        // Verify function signature exists
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text_auto;
    }

    #[test]
    fn test_prepare_selected_text_conversion_signature() {
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<Option<SelectedTextConversion>> =
            prepare_selected_text_conversion;
    }

    /// T3 (f): неудача записи primary selection узнаваема — succeeded() =
    /// false, describe() называет упавшую запись.
    #[test]
    fn selection_buffer_outcome_reports_failures() {
        let success = SelectionBufferOutcome::default();
        assert!(success.succeeded());
        assert_eq!(success.describe(), "");

        let failed = SelectionBufferOutcome {
            selection_error: Some(ClipboardError::NotAvailable),
        };
        assert!(!failed.succeeded());
        let describe = failed.describe();
        assert!(
            describe.contains("set_selection") && describe.contains("no clipboard backend"),
            "describe must name the failed selection write: {describe}"
        );

        let timed_out = SelectionBufferOutcome {
            selection_error: Some(ClipboardError::Timeout),
        };
        assert!(!timed_out.succeeded());
        assert!(timed_out.describe().contains("set_selection"));
    }

    /// K12a: заглушка PasteClipboard — детерминированный «старый» текст,
    /// задаваемый исход ошибки stage, и журнал вызовов stage/restore.
    struct FakePasteClipboard {
        /// «Старый» текст CLIPBOARD, возвращаемый stage как saved.
        old: Option<String>,
        /// Исход stage: Ok — буфер доступен, Err — недоступен.
        stage_result: Result<(), ClipboardError>,
        staged: std::cell::RefCell<Vec<String>>,
        restored: std::cell::RefCell<Vec<Option<String>>>,
    }

    impl FakePasteClipboard {
        /// Буфер доступен, старый текст — `old`.
        fn available(old: &str) -> Self {
            Self {
                old: Some(old.to_string()),
                stage_result: Ok(()),
                staged: std::cell::RefCell::new(Vec::new()),
                restored: std::cell::RefCell::new(Vec::new()),
            }
        }

        /// Буфер недоступен — paste-путь не начинается.
        fn unavailable() -> Self {
            Self {
                old: None,
                stage_result: Err(ClipboardError::NotAvailable),
                staged: std::cell::RefCell::new(Vec::new()),
                restored: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl PasteClipboard for FakePasteClipboard {
        fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
            self.stage_result.clone()?;
            self.staged.borrow_mut().push(replacement.to_string());
            Ok(self.old.clone())
        }

        fn restore(&self, saved: Option<String>) {
            self.restored.borrow_mut().push(saved);
        }
    }

    #[test]
    fn paste_clipboard_staging_contract() {
        // K12a: stage сохраняет старый текст и сообщает его как saved;
        // недоступный буфер — Err, paste-путь не начинается.
        let clipboard = FakePasteClipboard::available("старый текст");
        let saved = clipboard
            .stage("замена")
            .expect("staging must succeed on the fake");
        assert_eq!(saved.as_deref(), Some("старый текст"));
        assert_eq!(*clipboard.staged.borrow(), vec!["замена".to_string()]);

        let unavailable = FakePasteClipboard::unavailable();
        assert!(
            unavailable.stage("замена").is_err(),
            "unavailable clipboard must not start the paste path"
        );
        assert!(unavailable.staged.borrow().is_empty());
    }

    #[test]
    fn platform_paste_clipboard_skips_restore_for_empty_saved() {
        // K12a: restore(None) — восстанавливать нечего, поток не заводится
        // и внешних эффектов нет.
        let clipboard = PlatformPasteClipboard;
        clipboard.restore(None);
    }
}
