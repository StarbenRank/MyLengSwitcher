//! Selected text conversion module.
//!
//! This module provides functionality to convert selected text using
//! clipboard backend and the decision engine.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;

use myswitcher_core::{Decision, DecisionContext, DecisionReason, FieldKind, Layout};
use myswitcher_platform::clipboard::{
    store_paste_once_child, take_paste_once_child, PasteOnceChild,
};
use myswitcher_platform::{
    capture_active_window_context, get_clipboard_backend, ActiveWindowContext, ClipboardError,
    ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS,
};
use tracing::{debug, info, warn};

use crate::app::DaemonApp;

/// Таймаут чтения primary selection при захвате выделения (фаза 1): короче
/// общего `DEFAULT_SELECTION_TIMEOUT_MS` (500 мс), чтобы долгий опрос
/// `wl-paste`/`xclip` не задерживал жест/хоткей.
pub const SELECTION_CAPTURE_TIMEOUT_MS: u64 = 250;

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

    /// L3/Ctrl+C fallback: захват через Ctrl+C уже затёр исходный CLIPBOARD
    /// выделенным текстом, поэтому обычный `stage` сохранил бы как backup
    /// захваченный текст. Явный `backup` позволяет записать `replacement` без
    /// предварительного восстановления буфера и вернуть именно исходный
    /// backup для последующего `restore` (`None` — исходный буфер был пуст).
    /// Default подходит тестовым фейкам: stage выполняется как обычно, а
    /// сохранённым baseline считается переданный backup.
    fn stage_with_backup(
        &self,
        replacement: &str,
        backup: Option<String>,
    ) -> ClipboardResult<Option<String>> {
        self.stage(replacement)?;
        Ok(backup)
    }

    /// Восстановить сохранённый старый текст CLIPBOARD после вставки.
    /// Вызывается в любом исходе paste-пути; production откладывает
    /// восстановление на ~300 мс (приложение должно успеть вставить).
    /// `None` — восстанавливать нечего. `our_replacement` — что мы записали
    /// в буфер: M6, восстановление слепо затирало пользовательскую копию,
    /// сделанную в окне задержки; теперь буфер перечитывается (ограниченно,
    /// ошибка чтения — отказ от восстановления) и старый текст возвращается,
    /// если буфер пуст (paste-once потреблён/очищен) или всё ещё содержит наш
    /// replacement; другое непустое пользовательское содержимое не затирается.
    fn restore(&self, saved: Option<String>, our_replacement: &str);
}

/// M6/H2: исход проверки владения CLIPBOARD перед восстановлением.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardRestoreDecision {
    /// Буфер пуст (paste-once потреблён/очищен) или всё ещё содержит наш
    /// replacement — вернуть сохранённый текст.
    Restore,
    /// Пользователь скопировал своё непустое содержимое в окне задержки —
    /// его текст не трогаем.
    SkipChanged,
    /// Буфер не удалось перечитать — слепая запись опаснее отказа.
    SkipReadFailed,
}

/// M6/H2: чистая функция решения о восстановлении по текущему содержимому
/// буфера (или ошибке чтения) и нашему replacement. Вынесена из потока
/// восстановления, чтобы владение пинилось юнит-тестами: пустой буфер после
/// paste-once потребления и неизменный replacement → Restore; другое непустое
/// содержимое → SkipChanged; ошибка чтения → SkipReadFailed.
fn clipboard_restore_decision(
    current: Result<&str, ClipboardError>,
    our_replacement: &str,
) -> ClipboardRestoreDecision {
    match current {
        Err(_) => ClipboardRestoreDecision::SkipReadFailed,
        Ok(text) if text.is_empty() || text == our_replacement => {
            ClipboardRestoreDecision::Restore
        }
        Ok(_) => ClipboardRestoreDecision::SkipChanged,
    }
}

/// Проверка readback после staging foreground-служителя: буфер обязан
/// байт-в-байт совпадать с replacement. Чистая функция для юнит-тестов:
/// ошибка чтения и несовпадение одинаково запрещают вставку.
fn staged_readback_matches(
    current: Result<&str, &ClipboardError>,
    replacement: &str,
) -> bool {
    matches!(current, Ok(text) if text == replacement)
}

/// Исполняет восстановление сохранённого CLIPBOARD после paste-пути. Вынесено
/// из потока, чтобы юнит-тесты гоняли настоящую логику ожидания/решения/записи
/// без живого буфера обмена: сначала завершает и перерисовывает foreground-
/// служителя `wl-copy` (`terminate`, kill+reap) ДО проверки владения, затем
/// перечитывает буфер; пустой или всё ещё наш replacement → пишет сохранённый
/// текст; другое непустое содержимое (пользователь скопировал новое) не
/// трогает; ошибка чтения — отказ от записи.
fn restore_saved_clipboard(
    saved: &str,
    our_replacement: &str,
    foreground: Option<PasteOnceChild>,
    read_current: impl FnOnce() -> ClipboardResult<String>,
    write_saved: impl FnOnce(&str) -> ClipboardResult<()>,
) {
    if let Some(child) = foreground {
        child.terminate();
    }
    // M6: проверка владения буфером перед восстановлением. Чтение ограничено
    // таймаутом бэкенда; ошибка чтения — отказ от восстановления (слепая
    // запись опаснее). Решение — чистая функция (`clipboard_restore_decision`).
    let current = read_current();
    let read_error = match &current {
        Err(error) => Some(error.to_string()),
        Ok(_) => None,
    };
    match clipboard_restore_decision(
        current
            .as_ref()
            .map(String::as_str)
            .map_err(|error| error.clone()),
        our_replacement,
    ) {
        ClipboardRestoreDecision::Restore => {
            if let Err(error) = write_saved(saved) {
                warn!("failed to restore clipboard after paste: {error}");
            }
        }
        ClipboardRestoreDecision::SkipChanged => {
            // Пользователь скопировал своё в окне задержки — не затираем.
            info!("clipboard changed after paste (user copy); keeping user content");
        }
        ClipboardRestoreDecision::SkipReadFailed => {
            debug!(
                "clipboard ownership check skipped restore (read failed: {})",
                read_error.as_deref().unwrap_or("unknown error")
            );
        }
    }
}

/// Откатывает неудавшийся staging foreground-служителя. Сначала завершает и
/// перерисовывает служителя, затем перечитывает CLIPBOARD и возвращает
/// сохранённый baseline только при владении буфером (пуст или всё ещё наш
/// replacement) через ownership-проверенный [`restore_saved_clipboard`];
/// пользовательская копия или ошибка перечитывания не затираются. Пустой
/// baseline восстанавливать нечего — только зачищаем служителя.
fn rollback_failed_staging(
    baseline_for_recovery: &str,
    our_replacement: &str,
    foreground: Option<PasteOnceChild>,
    read_current: impl FnOnce() -> ClipboardResult<String>,
    write_saved: impl FnOnce(&str) -> ClipboardResult<()>,
) {
    if baseline_for_recovery.is_empty() {
        if let Some(child) = foreground {
            child.terminate();
        }
        return;
    }
    restore_saved_clipboard(
        baseline_for_recovery,
        our_replacement,
        foreground,
        read_current,
        write_saved,
    );
}

/// Завершает staging foreground-служителя: проверяет readback на точное
/// совпадение с `replacement`, а при ошибке/несовпадении откатывает staging
/// через [`rollback_failed_staging`], не затирая пользовательскую копию.
fn finish_foreground_staging<R, W>(
    replacement: &str,
    baseline_for_recovery: &str,
    foreground: Option<PasteOnceChild>,
    mut read_clipboard: R,
    write_clipboard: W,
) -> ClipboardResult<Option<PasteOnceChild>>
where
    R: FnMut() -> ClipboardResult<String>,
    W: FnOnce(&str) -> ClipboardResult<()>,
{
    let Some(child) = foreground else {
        // Не-wl бэкенды пишут CLIPBOARD синхронно, служителя нет.
        return Ok(None);
    };
    // Bounded readback: foreground-сервер обязан отдавать ровно
    // replacement; иначе вставка вставила бы старый/пустой буфер.
    let readback = read_clipboard();
    if staged_readback_matches(readback.as_deref(), replacement) {
        return Ok(Some(child));
    }
    let reason = match &readback {
        Ok(_) => "readback mismatch",
        Err(_) => "readback error",
    };
    // Сообщение не содержит текста буфера/replacement.
    rollback_failed_staging(
        baseline_for_recovery,
        replacement,
        Some(child),
        read_clipboard,
        write_clipboard,
    );
    Err(ClipboardError::CommandFailed(format!(
        "foreground clipboard staging failed ({reason}); refusing to paste stale clipboard"
    )))
}

/// Операции с CLIPBOARD для сериализованной цепочки конвертаций. Production-
/// реализация ([`PlatformTransport`]) работает с реальным backend'ом; тесты
/// подставляют детерминированный fake и управляемый планировщик restore.
trait PasteClipboardTransport: Send + Sync {
    fn read_clipboard(&self) -> ClipboardResult<String>;
    fn stage_replacement(
        &self,
        replacement: &str,
        baseline_for_recovery: &str,
    ) -> ClipboardResult<Option<PasteOnceChild>>;
    fn write_clipboard(&self, text: &str) -> ClipboardResult<()>;
    fn store_child(&self, child: Option<PasteOnceChild>);
    fn take_child(&self) -> Option<PasteOnceChild>;
}

/// Планировщик отложенного восстановления: production спит в отдельном
/// потоке, тесты кладут задачу в очередь и исполняют её вручную.
trait RestoreScheduler: Send + Sync {
    fn schedule(
        &self,
        delay: Duration,
        thread_name: &'static str,
        task: Box<dyn FnOnce() + Send + 'static>,
    );
}

#[derive(Debug)]
struct StagedConversionRecord {
    generation: u64,
    replacement: String,
    saved: Option<String>,
    restore_scheduled: bool,
}

/// Состояние цепочки staging'а CLIPBOARD. `latest_generation` — владелец
/// текущего staged-содержимого; `baseline_raw` — исходный пользовательский
/// буфер до первой конвертации в цепочке (его и возвращает restore последней
/// конвертации, даже если промежуточные stage видели replacement прошлой).
#[derive(Debug, Default)]
struct ClipboardChainState {
    next_generation: u64,
    latest_generation: Option<u64>,
    baseline_raw: String,
    stages: Vec<StagedConversionRecord>,
}

fn lock_chain_state(state: &Mutex<ClipboardChainState>) -> MutexGuard<'_, ClipboardChainState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Сериализованная реализация [`PasteClipboard`]: stage и восстановления
/// выполняются под одним мьютексом, поэтому параллельные конвертации не
/// перетирают буфер и не восстанавливают чужой snapshot. Владение привязано к
/// generation: restore применяется только владельцем последнего stage, а
/// исходный baseline восстанавливается после последней конвертации цепочки.
struct SerializedPasteClipboard<T, S> {
    transport: Arc<T>,
    scheduler: S,
    state: Arc<Mutex<ClipboardChainState>>,
}

impl<T, S> SerializedPasteClipboard<T, S>
where
    T: PasteClipboardTransport + 'static,
    S: RestoreScheduler,
{
    fn new(transport: T, scheduler: S) -> Self {
        Self {
            transport: Arc::new(transport),
            scheduler,
            state: Arc::new(Mutex::new(ClipboardChainState::default())),
        }
    }

    /// Fallback для restore без записи stage (например, прямой вызов
    /// `restore(None, ...)` в существующем контракте): прежняя логика с
    /// проверкой владения по текущему содержимому буфера.
    fn restore_without_record(&self, saved: Option<String>, our_replacement: &str) {
        let paste_once = self.transport.take_child();
        let Some(text) = saved else {
            if let Some(child) = paste_once {
                self.scheduler.schedule(
                    Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS),
                    "clipboard-cleanup",
                    Box::new(move || child.terminate()),
                );
            }
            return;
        };
        let replacement = our_replacement.to_string();
        let transport = Arc::clone(&self.transport);
        self.scheduler.schedule(
            Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS),
            "clipboard-restore",
            Box::new(move || {
                let restore_started = std::time::Instant::now();
                restore_saved_clipboard(
                    &text,
                    &replacement,
                    paste_once,
                    || transport.read_clipboard(),
                    |restored| transport.write_clipboard(restored),
                );
                crate::replacement::trace_clipboard_restore(
                    restore_started.elapsed().as_millis() as u64
                );
            }),
        );
    }

    /// Общая запись staged-конвертации с уже определённым исходным baseline:
    /// и для обычного `stage` (baseline из текущего CLIPBOARD/цепочки), и для
    /// Ctrl+C fallback с явным исходным backup.
    fn stage_with_baseline_locked(
        &self,
        state: &mut ClipboardChainState,
        replacement: &str,
        baseline_raw: String,
    ) -> ClipboardResult<Option<String>> {
        // Запись replacement идёт под тем же мьютексом, что и restore: цепочка
        // stage/restore полностью сериализована.
        let child = self
            .transport
            .stage_replacement(replacement, &baseline_raw)?;
        if let Some(child) = child {
            self.transport.store_child(Some(child));
        }
        let generation = state.next_generation.wrapping_add(1);
        state.next_generation = generation;
        state.baseline_raw = baseline_raw.clone();
        state.latest_generation = Some(generation);
        let saved = (!baseline_raw.is_empty()).then_some(baseline_raw);
        state.stages.push(StagedConversionRecord {
            generation,
            replacement: replacement.to_string(),
            saved: saved.clone(),
            restore_scheduled: false,
        });
        Ok(saved)
    }
}

impl<T, S> PasteClipboard for SerializedPasteClipboard<T, S>
where
    T: PasteClipboardTransport + 'static,
    S: RestoreScheduler,
{
    fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
        let mut state = lock_chain_state(&self.state);
        let current = self.transport.read_clipboard()?;
        let chained = state
            .latest_generation
            .and_then(|latest| {
                state
                    .stages
                    .iter()
                    .find(|record| record.generation == latest)
            })
            .is_some_and(|record| current.is_empty() || current == record.replacement);
        let baseline_raw = if chained {
            state.baseline_raw.clone()
        } else {
            current
        };
        self.stage_with_baseline_locked(&mut state, replacement, baseline_raw)
    }

    fn stage_with_backup(
        &self,
        replacement: &str,
        backup: Option<String>,
    ) -> ClipboardResult<Option<String>> {
        let mut state = lock_chain_state(&self.state);
        self.stage_with_baseline_locked(&mut state, replacement, backup.unwrap_or_default())
    }

    fn restore(&self, saved: Option<String>, our_replacement: &str) {
        let recorded = {
            let mut state = lock_chain_state(&self.state);
            state
                .stages
                .iter()
                .position(|record| {
                    !record.restore_scheduled
                        && record.replacement == our_replacement
                        && record.saved == saved
                })
                .map(|index| {
                    state.stages[index].restore_scheduled = true;
                    let generation = state.stages[index].generation;
                    let is_latest = state.latest_generation == Some(generation);
                    let child = if is_latest {
                        self.transport.take_child()
                    } else {
                        None
                    };
                    (generation, child)
                })
        };
        let Some((generation, child)) = recorded else {
            self.restore_without_record(saved, our_replacement);
            return;
        };
        let state = Arc::clone(&self.state);
        let transport = Arc::clone(&self.transport);
        self.scheduler.schedule(
            Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS),
            "clipboard-restore",
            Box::new(move || {
                let restore_started = std::time::Instant::now();
                let mut state = lock_chain_state(&state);
                let Some(index) = state
                    .stages
                    .iter()
                    .position(|record| record.generation == generation)
                else {
                    drop(state);
                    if let Some(child) = child {
                        child.terminate();
                    }
                    return;
                };
                let record = state.stages.remove(index);
                if state.latest_generation != Some(generation) {
                    // Более новая конвертация уже владеет буфером — старый
                    // restore не имеет права затирать её staged-содержимое.
                    drop(state);
                    if let Some(child) = child {
                        child.terminate();
                    }
                    return;
                }
                // Последний владелец: цепочка завершена, baseline вернётся
                // после проверки владения (пользовательская копия в окне
                // задержки по-прежнему не затирается).
                state.latest_generation = None;
                state.baseline_raw.clear();
                match record.saved {
                    Some(saved_text) => {
                        restore_saved_clipboard(
                            &saved_text,
                            &record.replacement,
                            child,
                            || transport.read_clipboard(),
                            |restored| transport.write_clipboard(restored),
                        );
                        crate::replacement::trace_clipboard_restore(
                            restore_started.elapsed().as_millis() as u64,
                        );
                    }
                    None => {
                        if let Some(child) = child {
                            child.terminate();
                        }
                    }
                }
            }),
        );
    }
}

struct ThreadRestoreScheduler;

impl RestoreScheduler for ThreadRestoreScheduler {
    fn schedule(
        &self,
        delay: Duration,
        thread_name: &'static str,
        task: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let spawn = thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                thread::sleep(delay);
                task();
            });
        if let Err(error) = spawn {
            // Замыкание с handle уже дропнуто -> Drop убивает и
            // перерисовывает ребёнка синхронно.
            warn!("failed to spawn {thread_name} thread: {error}");
        }
    }
}

struct PlatformTransport;

impl PasteClipboardTransport for PlatformTransport {
    fn read_clipboard(&self) -> ClipboardResult<String> {
        let backend = get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
        // T5a granularity: bounded clipboard I/O runs on the backend handler
        // thread; pulse the heartbeat while the external timeout is pending.
        crate::watchdog::run_with_bounded_progress(
            Duration::from_millis(DEFAULT_SELECTION_TIMEOUT_MS + 100),
            || backend.get_clipboard(DEFAULT_SELECTION_TIMEOUT_MS),
        )
    }

    fn stage_replacement(
        &self,
        replacement: &str,
        baseline_for_recovery: &str,
    ) -> ClipboardResult<Option<PasteOnceChild>> {
        let backend = get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
        const CLIPBOARD_PROGRESS_BUDGET: Duration =
            Duration::from_millis(DEFAULT_SELECTION_TIMEOUT_MS + 200);
        // Сбросить handle прошлой конвертации (если остался) и записать
        // replacement: на wl-clipboard это foreground-служитель, который
        // живёт до явного terminate в restore-потоке.
        store_paste_once_child(None);
        let foreground =
            crate::watchdog::run_with_bounded_progress(CLIPBOARD_PROGRESS_BUDGET, || {
                backend.set_clipboard_for_paste(replacement)
            })?;
        let result = finish_foreground_staging(
            replacement,
            baseline_for_recovery,
            foreground,
            || {
                crate::watchdog::run_with_bounded_progress(
                    Duration::from_millis(DEFAULT_SELECTION_TIMEOUT_MS + 100),
                    || backend.get_clipboard(DEFAULT_SELECTION_TIMEOUT_MS),
                )
            },
            |saved| {
                crate::watchdog::run_with_bounded_progress(CLIPBOARD_PROGRESS_BUDGET, || {
                    backend.set_clipboard(saved)
                })
            },
        );
        // Сообщение об ошибке не содержит текста буфера/replacement.
        if result.is_err() {
            store_paste_once_child(None);
        }
        result
    }

    fn write_clipboard(&self, text: &str) -> ClipboardResult<()> {
        let backend = get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
        backend.set_clipboard(text)
    }

    fn store_child(&self, child: Option<PasteOnceChild>) {
        store_paste_once_child(child);
    }

    fn take_child(&self) -> Option<PasteOnceChild> {
        take_paste_once_child()
    }
}

/// K12a: production-реализация — реальный буфер обмена через auto-detected
/// backend (`xclip`/`xsel`/`wl-copy`, fallback arboard).
pub struct PlatformPasteClipboard;

fn platform_paste_clipboard(
) -> &'static SerializedPasteClipboard<PlatformTransport, ThreadRestoreScheduler> {
    static INNER: OnceLock<SerializedPasteClipboard<PlatformTransport, ThreadRestoreScheduler>> =
        OnceLock::new();
    INNER.get_or_init(|| SerializedPasteClipboard::new(PlatformTransport, ThreadRestoreScheduler))
}

impl PasteClipboard for PlatformPasteClipboard {
    fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
        platform_paste_clipboard().stage(replacement)
    }

    fn stage_with_backup(
        &self,
        replacement: &str,
        backup: Option<String>,
    ) -> ClipboardResult<Option<String>> {
        platform_paste_clipboard().stage_with_backup(replacement, backup)
    }

    fn restore(&self, saved: Option<String>, our_replacement: &str) {
        platform_paste_clipboard().restore(saved, our_replacement);
    }
}

/// Wave A3.1: запись replacement в primary selection после успешной замены
/// выделения. Шов для контекстного поведения: DoubleShift больше не пишет
/// primary (иначе наш `wl-copy --primary` создаёт новый offer, watcher
/// реактивирует выделение и второй DoubleShift дублирует текст), а
/// IPC/хоткей `ConvertSelection` сохраняют прежнюю семантику T3.
pub trait PrimarySelectionStore {
    fn store(&self, replacement: &str) -> SelectionBufferOutcome;
}

/// DoubleShift-путь: primary не трогаем (результат уже вставлен в
/// приложение; primary остаётся у исходного владельца).
pub struct NoopPrimarySelectionStore;

impl PrimarySelectionStore for NoopPrimarySelectionStore {
    fn store(&self, _replacement: &str) -> SelectionBufferOutcome {
        SelectionBufferOutcome::default()
    }
}

/// Production-путь IPC/хоткея `ConvertSelection`: запись primary во внешнем
/// подпроцессе (`wl-copy --primary`/`xclip`/`xsel`) в отдельном потоке.
pub struct PlatformPrimarySelectionStore;

impl PrimarySelectionStore for PlatformPrimarySelectionStore {
    fn store(&self, replacement: &str) -> SelectionBufferOutcome {
        crate::interactive::spawn_selection_store_and_wait(replacement)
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
    // M3 (наблюдаемый исход): IPC-путь не инжектит, и демон не знает,
    // вставит ли клиент staged-текст. Честная классификация по факту:
    // запись буферов удалась — конверсия staged (учёт
    // selected_text_conversions + обучение; corrected_words и active_layout
    // НЕ двигаются — применение на экране не наблюдалось); запись
    // сорвалась — Failed (last_error уже выставлен commit'ом); замена
    // совпала с текстом — конвертировать нечего, только классификация
    // решения.
    match buffers.as_ref() {
        Some(outcome) => {
            commit_selected_text_conversion(
                app,
                &selection,
                &planned.replacement,
                planned.target_layout.clone(),
                &planned.decision,
                Some(outcome),
            );
            if outcome.succeeded() {
                app.stats.record_selected_text_conversion();
            } else {
                app.record_failed();
            }
        }
        None => app.record_decision_observation(&planned.decision),
    }
    Ok(Some(conversion))
}

/// Фаза 1 (вне мьютекса): чтение выделения clipboard-бэкендом — внешний
/// подпроцесс (`xclip`/`xsel`/`wl-paste`, таймаут до
/// [`SELECTION_CAPTURE_TIMEOUT_MS`] = 250 мс). `Ok(None)` — выделение пустое.
pub fn capture_selection_text() -> ClipboardResult<Option<String>> {
    let backend =
        myswitcher_platform::get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
    let selection = crate::watchdog::run_with_bounded_progress(
        Duration::from_millis(SELECTION_CAPTURE_TIMEOUT_MS + 100),
        || backend.get_selection(SELECTION_CAPTURE_TIMEOUT_MS),
    )?;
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

/// Wave A3: стратегия конвертации выделенного текста — шов для будущего
/// «умного движка». DoubleShift по выделению использует [`Self::PureRelayout`]
/// (строгое перекладывание по таблице клавиш), IPC `ConvertSelection` и
/// откат по конфигу — [`Self::Engine`]. Добавление будущей умной стратегии
/// не меняет путь вставки/буферов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionConversionStrategy {
    /// Детерминированное перекладывание всех букв/клавиш-букв по таблице
    /// раскладки без словарных гейтов движка.
    PureRelayout,
    /// Прежний путь через движок (ConvertSelection, manual non-force).
    Engine,
}

impl SelectionConversionStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PureRelayout => "pure",
            Self::Engine => "engine",
        }
    }

    /// Выбор стратегии DoubleShift по флагу
    /// `features.selection_pure_relayout`.
    pub fn for_doubleshift(selection_pure_relayout: bool) -> Self {
        if selection_pure_relayout {
            Self::PureRelayout
        } else {
            Self::Engine
        }
    }
}

/// Фаза 2 (под мьютексом, быстрый in-memory шаг): решение движка по
/// выделению (прежний путь ConvertSelection, manual non-force).
pub fn decide_selected_text(
    app: &mut DaemonApp,
    selection: &str,
    active_window: Option<ActiveWindowContext>,
) -> SelectedTextDecision {
    decide_selected_text_with_strategy(
        app,
        selection,
        active_window,
        SelectionConversionStrategy::Engine,
    )
}

/// Фаза 2 по выбранной стратегии: [`SelectionConversionStrategy::Engine`]
/// сохраняет прежнее поведение движка, [`SelectionConversionStrategy::PureRelayout`]
/// выполняет чистое перекладывание строго по таблице клавиш.
pub fn decide_selected_text_with_strategy(
    app: &mut DaemonApp,
    selection: &str,
    active_window: Option<ActiveWindowContext>,
    strategy: SelectionConversionStrategy,
) -> SelectedTextDecision {
    match strategy {
        SelectionConversionStrategy::Engine => {
            decide_selected_text_engine(app, selection, active_window)
        }
        SelectionConversionStrategy::PureRelayout => {
            decide_selected_text_pure(app, selection)
        }
    }
}

fn decide_selected_text_engine(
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

fn decide_selected_text_pure(app: &DaemonApp, selection: &str) -> SelectedTextDecision {
    let (replacement, target_layout) =
        myswitcher_core::keyboard::pure_relayout_selection(selection, &app.active_layout);
    let decision = if replacement != selection {
        Decision::replace(
            replacement.clone(),
            Some(target_layout.clone()),
            1.0,
            vec![
                DecisionReason::ManualRequest,
                DecisionReason::LayoutMapped,
            ],
            format!(
                "pure selection relayout: strict key-table mapping to {}",
                target_layout.as_code()
            ),
        )
    } else {
        Decision::keep(
            DecisionReason::AlreadyBestCandidate,
            "pure selection relayout: nothing to map",
        )
    };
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

/// Фаза 4 (под мьютексом, быстрый шаг): learning конвертации. Вызывается
/// вызывающим ТОЛЬКО при терминальном ReplacementOutcome::Applied —
/// статистика (corrected_words/active_layout/selected_text_conversions)
/// пишется там же через record_applied, не здесь. Ручная коррекция пишется
/// в learning только при успешной записи primary selection (T3 (f)).
/// `buffers: None` — selection не трогали (замена совпала с исходником).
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
    fn selection_capture_timeout_bounded() {
        assert_eq!(SELECTION_CAPTURE_TIMEOUT_MS, 250);
    }

    #[test]
    fn selection_restore_decision_restores_consumed_and_own_content() {
        // H2: paste-once consumption leaves CLIPBOARD empty — saved text must
        // be restored (not skipped). Still our replacement also restores; a
        // different non-empty user copy is kept untouched (M6).
        assert_eq!(
            clipboard_restore_decision(Ok(""), "наша замена"),
            ClipboardRestoreDecision::Restore
        );
        assert_eq!(
            clipboard_restore_decision(Ok("наша замена"), "наша замена"),
            ClipboardRestoreDecision::Restore
        );
        assert_eq!(
            clipboard_restore_decision(Ok("пользователь скопировал своё"), "наша замена"),
            ClipboardRestoreDecision::SkipChanged
        );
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

        fn restore(&self, saved: Option<String>, _our_replacement: &str) {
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
    fn clipboard_restore_decision_covers_unchanged_changed_and_read_error() {
        // M6/H2: продукция исполняет ровно это решение: буфер не тронут →
        // Restore; пустой (paste-once потреблён) → Restore; пользователь
        // скопировал своё непустое в окне → SkipChanged (не затираем); чтение
        // упало → SkipReadFailed (слепая запись опаснее отказа).
        assert_eq!(
            clipboard_restore_decision(Ok("replacement"), "replacement"),
            ClipboardRestoreDecision::Restore
        );
        assert_eq!(
            clipboard_restore_decision(Ok("user's own copy"), "replacement"),
            ClipboardRestoreDecision::SkipChanged
        );
        assert_eq!(
            clipboard_restore_decision(Err(ClipboardError::NotAvailable), "replacement"),
            ClipboardRestoreDecision::SkipReadFailed
        );
        // Пустой буфер — потреблённый paste-once: сохранённое восстанавливаем.
        assert_eq!(
            clipboard_restore_decision(Ok(""), "replacement"),
            ClipboardRestoreDecision::Restore
        );
    }

    #[test]
    fn paste_once_restore_restores_saved_after_consumption() {
        // H2: реальная логика восстановления — пустой буфер после paste-once
        // потребления возвращает сохранённый текст; неизменный replacement
        // тоже; другое непустое пользовательское содержимое не затирается.
        let saved = "старый текст";
        let writes = std::cell::RefCell::new(Vec::<String>::new());
        restore_saved_clipboard(
            saved,
            "replacement",
            None,
            || Ok(String::new()),
            |text| {
                writes.borrow_mut().push(text.to_string());
                Ok(())
            },
        );
        assert_eq!(*writes.borrow(), vec![saved.to_string()]);

        let unchanged_writes = std::cell::RefCell::new(Vec::<String>::new());
        restore_saved_clipboard(
            saved,
            "replacement",
            None,
            || Ok("replacement".to_string()),
            |text| {
                unchanged_writes.borrow_mut().push(text.to_string());
                Ok(())
            },
        );
        assert_eq!(*unchanged_writes.borrow(), vec![saved.to_string()]);

        let user_writes = std::cell::RefCell::new(Vec::<String>::new());
        restore_saved_clipboard(
            saved,
            "replacement",
            None,
            || Ok("user copied this".to_string()),
            |text| {
                user_writes.borrow_mut().push(text.to_string());
                Ok(())
            },
        );
        assert!(
            user_writes.borrow().is_empty(),
            "non-empty user copy during the restore delay must not be overwritten"
        );
    }

    #[test]
    fn restore_preserves_saved_trailing_newline() {
        // M16: сохранённый текст с завершающим '\n' восстанавливается байт-в-байт.
        let saved = "строка\n";
        let written = std::cell::RefCell::new(None::<String>);
        restore_saved_clipboard(
            saved,
            "replacement",
            None,
            || Ok(String::new()),
            |text| {
                *written.borrow_mut() = Some(text.to_string());
                Ok(())
            },
        );
        assert_eq!(written.borrow().as_deref(), Some(saved));
    }

    #[test]
    fn staged_readback_requires_exact_replacement_match() {
        assert!(staged_readback_matches(Ok("replacement"), "replacement"));
        assert!(!staged_readback_matches(Ok("replacement "), "replacement"));
        assert!(!staged_readback_matches(Ok(""), "replacement"));
        assert!(!staged_readback_matches(
            Err(&ClipboardError::Timeout),
            "replacement"
        ));
    }

    #[test]
    fn platform_paste_clipboard_skips_restore_for_empty_saved() {
        // K12a/H7: restore(None) — восстанавливать нечего, поток записи
        // старого текста не заводится; foreground-служитель забирается из
        // слота сразу, а его зачистка идёт асинхронно: после restore-задержки
        // служитель убивается и перерисовывается (kill+reap), буфер не
        // читается и не пишется.
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let pid = child.id();
        store_paste_once_child(Some(PasteOnceChild::from_child(child)));
        PlatformPasteClipboard.restore(None, "whatever we staged");
        assert!(
            take_paste_once_child().is_none(),
            "empty-saved restore must take the child handle out of the slot"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "empty-saved restore must eventually kill and reap the foreground child (pid {pid})"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// L5/Run2: foreground-служитель не выходит сам — restore обязан убить и
    /// перерисовать его (terminate) ДО чтения буфера для проверки владения.
    #[test]
    fn restore_terminates_foreground_child_before_reading_clipboard() {
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("foreground stub must spawn");
        let pid = child.id();
        let started = std::time::Instant::now();
        let terminated_before_read = std::cell::Cell::new(None);
        restore_saved_clipboard(
            "saved",
            "replacement",
            Some(PasteOnceChild::from_child(child)),
            || {
                terminated_before_read
                    .set(Some(!std::path::Path::new(&format!("/proc/{pid}")).exists()));
                Ok(String::new())
            },
            |_text| Ok(()),
        );
        assert_eq!(
            terminated_before_read.get(),
            Some(true),
            "foreground child must be killed+reaped before the ownership read"
        );
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "foreground child must not leak after restore (pid {pid})"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "terminating a live foreground child must be prompt: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn restore_preserves_user_copy_with_foreground_child() {
        // M6: пользователь скопировал своё в окне задержки — foreground-
        // служитель всё равно зачищается, но сохранённый текст не пишется.
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("foreground stub must spawn");
        let wrote = std::cell::Cell::new(false);
        restore_saved_clipboard(
            "saved",
            "replacement",
            Some(PasteOnceChild::from_child(child)),
            || Ok("user's own copy".to_string()),
            |_text| {
                wrote.set(true);
                Ok(())
            },
        );
        assert!(
            !wrote.get(),
            "changed user clipboard must survive restore untouched"
        );
    }

    #[test]
    fn restore_skips_write_when_ownership_read_fails() {
        // M6: ошибка перечитывания буфера — отказ от восстановления (слепая
        // запись опаснее), foreground-служитель при этом зачищен.
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("foreground stub must spawn");
        let pid = child.id();
        let wrote = std::cell::Cell::new(false);
        restore_saved_clipboard(
            "saved",
            "replacement",
            Some(PasteOnceChild::from_child(child)),
            || Err(ClipboardError::Timeout),
            |_text| {
                wrote.set(true);
                Ok(())
            },
        );
        assert!(!wrote.get(), "read failure must skip restoring the clipboard");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "foreground child must be terminated even when read fails (pid {pid})"
        );
    }

    #[test]
    fn staging_readback_failure_preserves_user_clipboard_copy() {
        // Run-2 (RUN2-2): ошибка/несовпадение readback при staging не должна
        // слепо возвращать сохранённый baseline поверх пользовательской
        // копии, сделанной за это время. Сначала служитель убивается и
        // перерисовывается, затем буфер перечитывается для проверки владения.
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("foreground stub must spawn");
        let pid = child.id();
        let reads = std::cell::RefCell::new(std::collections::VecDeque::from([
            Ok("user copied during staging".to_string()),
            Ok("user copied during staging".to_string()),
        ]));
        let write_attempts = std::cell::RefCell::new(Vec::<String>::new());
        let read_calls = std::cell::Cell::new(0);
        let terminated_before_reread = std::cell::Cell::new(false);
        let error = match finish_foreground_staging(
            "replacement",
            "saved baseline",
            Some(PasteOnceChild::from_child(child)),
            || {
                let call = read_calls.get();
                read_calls.set(call + 1);
                if call == 1 {
                    terminated_before_reread
                        .set(!std::path::Path::new(&format!("/proc/{pid}")).exists());
                }
                reads
                    .borrow_mut()
                    .pop_front()
                    .expect("readback and ownership re-read")
            },
            |text| {
                write_attempts.borrow_mut().push(text.to_string());
                Ok(())
            },
        ) {
            Ok(_) => panic!("readback mismatch must fail staging"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, ClipboardError::CommandFailed(message) if message.contains("readback mismatch")),
            "unexpected staging error: {error}"
        );
        assert_eq!(
            read_calls.get(),
            2,
            "readback failure must re-read clipboard"
        );
        assert!(
            terminated_before_reread.get(),
            "foreground child must be terminated before the ownership re-read"
        );
        assert!(
            write_attempts.borrow().is_empty(),
            "user copy made during staging must not be overwritten by saved baseline"
        );
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "foreground child must not leak after failed staging (pid {pid})"
        );
    }

    #[test]
    fn staging_readback_failure_restores_baseline_only_when_owned() {
        fn run_case(
            baseline: &str,
            readback: ClipboardResult<String>,
            reread: ClipboardResult<String>,
        ) -> Vec<String> {
            let child = std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .expect("foreground stub must spawn");
            let reads =
                std::cell::RefCell::new(std::collections::VecDeque::from([readback, reread]));
            let writes = std::cell::RefCell::new(Vec::<String>::new());
            let error = match finish_foreground_staging(
                "replacement",
                baseline,
                Some(PasteOnceChild::from_child(child)),
                || reads.borrow_mut().pop_front().expect("readback"),
                |text| {
                    writes.borrow_mut().push(text.to_string());
                    Ok(())
                },
            ) {
                Ok(_) => panic!("readback failure must fail staging"),
                Err(error) => error,
            };
            assert!(
                matches!(error, ClipboardError::CommandFailed(_)),
                "unexpected staging error: {error}"
            );
            writes.into_inner()
        }

        // Буфер всё ещё наш replacement или пуст — владение наше, baseline
        // возвращается.
        assert_eq!(
            run_case(
                "saved baseline",
                Ok("replacement ".to_string()),
                Ok("replacement".to_string()),
            ),
            vec!["saved baseline".to_string()]
        );
        assert_eq!(
            run_case(
                "saved baseline",
                Err(ClipboardError::Timeout),
                Ok(String::new()),
            ),
            vec!["saved baseline".to_string()]
        );
        // Пользовательская копия или ошибка перечитывания — не пишем.
        assert!(run_case(
            "saved baseline",
            Ok("user copy".to_string()),
            Ok("user copy".to_string()),
        )
        .is_empty());
        assert!(run_case(
            "saved baseline",
            Err(ClipboardError::Timeout),
            Err(ClipboardError::Timeout),
        )
        .is_empty());
        // Пустой baseline восстанавливать нечего — только зачистка служителя.
        assert!(run_case("", Ok("user copy".to_string()), Ok("user copy".to_string()),).is_empty());
    }

    #[derive(Debug, Default)]
    struct FakeSerializedClipboardState {
        content: String,
        staged: Vec<String>,
        writes: Vec<String>,
    }

    #[derive(Clone)]
    struct FakeSerializedTransport {
        state: Arc<Mutex<FakeSerializedClipboardState>>,
    }

    impl FakeSerializedTransport {
        fn new(initial: &str) -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeSerializedClipboardState {
                    content: initial.to_string(),
                    staged: Vec::new(),
                    writes: Vec::new(),
                })),
            }
        }

        fn content(&self) -> String {
            self.state
                .lock()
                .expect("fake clipboard lock")
                .content
                .clone()
        }

        fn staged(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("fake clipboard lock")
                .staged
                .clone()
        }

        fn writes(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("fake clipboard lock")
                .writes
                .clone()
        }
    }

    impl PasteClipboardTransport for FakeSerializedTransport {
        fn read_clipboard(&self) -> ClipboardResult<String> {
            Ok(self
                .state
                .lock()
                .expect("fake clipboard lock")
                .content
                .clone())
        }

        fn stage_replacement(
            &self,
            replacement: &str,
            _baseline_for_recovery: &str,
        ) -> ClipboardResult<Option<PasteOnceChild>> {
            let mut state = self.state.lock().expect("fake clipboard lock");
            state.staged.push(replacement.to_string());
            state.content = replacement.to_string();
            Ok(None)
        }

        fn write_clipboard(&self, text: &str) -> ClipboardResult<()> {
            let mut state = self.state.lock().expect("fake clipboard lock");
            state.writes.push(text.to_string());
            state.content = text.to_string();
            Ok(())
        }

        fn store_child(&self, _child: Option<PasteOnceChild>) {}

        fn take_child(&self) -> Option<PasteOnceChild> {
            None
        }
    }

    type PendingRestore = (Duration, &'static str, Box<dyn FnOnce() + Send + 'static>);

    #[derive(Clone, Default)]
    struct ManualRestoreScheduler {
        pending: Arc<Mutex<std::collections::VecDeque<PendingRestore>>>,
    }

    impl ManualRestoreScheduler {
        fn run_next(&self) -> (Duration, &'static str) {
            let (delay, thread_name, task) = self
                .pending
                .lock()
                .expect("scheduler lock")
                .pop_front()
                .expect("expected a pending restore task");
            task();
            (delay, thread_name)
        }
    }

    impl RestoreScheduler for ManualRestoreScheduler {
        fn schedule(
            &self,
            delay: Duration,
            thread_name: &'static str,
            task: Box<dyn FnOnce() + Send + 'static>,
        ) {
            self.pending
                .lock()
                .expect("scheduler lock")
                .push_back((delay, thread_name, task));
        }
    }

    #[test]
    fn selection_restore_serializes_concurrent_conversions() {
        let transport = FakeSerializedTransport::new("U");
        let scheduler = ManualRestoreScheduler::default();
        let clipboard = SerializedPasteClipboard::new(transport.clone(), scheduler.clone());

        let saved_a = clipboard
            .stage("replA")
            .expect("staging A must succeed on the fake transport");
        assert_eq!(saved_a.as_deref(), Some("U"));
        assert_eq!(transport.content(), "replA");

        // Restore A поставлен в очередь, но ещё не выполнился: конвертация B
        // успевает застать в CLIPBOARD наш replA и обязана унаследовать
        // исходный пользовательский baseline U, а не промежуточный replA.
        clipboard.restore(saved_a, "replA");
        let saved_b = clipboard
            .stage("replB")
            .expect("staging B must succeed on the fake transport");
        assert_eq!(
            saved_b.as_deref(),
            Some("U"),
            "B must inherit the original clipboard baseline, not A's replacement"
        );
        assert_eq!(transport.content(), "replB");
        clipboard.restore(saved_b, "replB");

        // Отложенные restore в порядке запуска: A уже не владелец (актуальна
        // generation B) и пропускается, B последним возвращает исходный U.
        let (delay_a, name_a) = scheduler.run_next();
        assert_eq!(
            delay_a,
            Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS)
        );
        assert_eq!(name_a, "clipboard-restore");
        assert_eq!(transport.content(), "replB");

        let (delay_b, name_b) = scheduler.run_next();
        assert_eq!(
            delay_b,
            Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS)
        );
        assert_eq!(name_b, "clipboard-restore");
        assert_eq!(
            transport.content(),
            "U",
            "final clipboard must be the original baseline U, not replA"
        );
        assert_eq!(
            transport.staged(),
            vec!["replA".to_string(), "replB".to_string()]
        );
        assert_eq!(transport.writes(), vec!["U".to_string()]);
    }

    #[test]
    fn explicit_backup_stage_preserves_original_backup_over_captured_text() {
        let transport = FakeSerializedTransport::new("captured selection");
        let scheduler = ManualRestoreScheduler::default();
        let clipboard = SerializedPasteClipboard::new(transport.clone(), scheduler.clone());

        let saved = clipboard
            .stage_with_backup("repl", Some("U".to_string()))
            .expect("explicit-backup staging must succeed on the fake transport");
        assert_eq!(saved.as_deref(), Some("U"));
        assert_eq!(transport.content(), "repl");
        assert_eq!(transport.staged(), vec!["repl".to_string()]);
        assert!(
            transport.writes().is_empty(),
            "explicit backup must not be pre-written before staging"
        );

        clipboard.restore(saved, "repl");
        let (delay, name) = scheduler.run_next();
        assert_eq!(
            delay,
            Duration::from_millis(PASTE_CLIPBOARD_RESTORE_DELAY_MS)
        );
        assert_eq!(name, "clipboard-restore");
        assert_eq!(
            transport.content(),
            "U",
            "restore must return the explicit original backup, not the captured text"
        );
        assert_eq!(transport.writes(), vec!["U".to_string()]);
    }
}
