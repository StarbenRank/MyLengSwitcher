use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use evdev::{Device, Key};
use myswitcher_config::{AppConfig, BackendConfig, BackendMode, CaptureMode, EngineTimings};
use myswitcher_core::{
    keyboard::remap_token, Decision, DecisionAction, DecisionContext, DecisionReason, FieldKind,
    Layout,
};
use myswitcher_platform::{
    capture_active_window_context, create_layout_controller, detect_session_type,
    evdev_button_to_platform, is_boundary_key, ActiveWindowContext, ClipboardResult,
    InjectionSuppressor, Injector, LayoutController, PlatformInputEvent, SessionType,
    UinputInjector, X11CaptureConfig, X11TestInjector,
};
use parking_lot::Mutex;
use tracing::{debug, error, info, warn};

use crate::app::DaemonApp;
use crate::health::BackendHealth;
use crate::hotkeys::{DoubleShiftDetector, HotkeyAction, SingleShiftDetector, SplitShiftTimings};
use crate::selected_text;

pub fn spawn_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    match preferred_mode {
        BackendMode::Evdev => {
            let stop_for_evdev = stop.clone();
            spawn_evdev_backend_thread(app.clone(), preferred_mode, stop_for_evdev).or_else(
                |error| {
                    let backend_config = { app.lock().config.backend.clone() };
                    let session = detect_session_type();
                    let Some(fallback_mode) = evdev_degraded_mode(&backend_config, session) else {
                        return Err(error);
                    };

                    warn!(
                        "evdev full-access backend unavailable: {error:#}; falling back to {fallback_mode:?} layout-only degraded mode"
                    );
                    spawn_layout_only_backend_thread(app, fallback_mode, stop, true)
                },
            )
        }
        BackendMode::X11Capture => {
            let stop_for_x11 = stop.clone();
            spawn_x11_capture_backend_thread(app.clone(), stop_for_x11).or_else(|error| {
                warn!(
                    "X11 capture backend unavailable: {error:#}; falling back to X11 layout-only mode"
                );
                spawn_layout_only_backend_thread(app, BackendMode::X11, stop, true)
            })
        }
        BackendMode::X11 | BackendMode::Wayland => {
            spawn_layout_only_backend_thread(app, preferred_mode, stop, false)
        }
        BackendMode::StdinDemo => {
            bail!("stdin-demo backend is handled directly by the daemon main loop")
        }
    }
}

fn spawn_evdev_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let backend_config = { app.lock().config.backend.clone() };
    // Passive capture (по умолчанию): клавиатуры не изымаются (EVIOCGRAB),
    // события доходят до системы сами — демон наблюдает и инжектирует
    // исправления через uinput. Отказ демона не может остановить ввод
    // (модель пассивного хука Caramba).
    let grab_devices = backend_config.capture_mode == CaptureMode::Grab;
    let mut devices = discover_keyboard_devices(&backend_config)?;
    if devices.is_empty() {
        bail!(
            "no keyboard input devices were found; check /dev/input permissions or backend.monitored_devices"
        );
    }
    let mut layout_controller = create_layout_controller(preferred_mode, Some(&backend_config));
    let backend_name = format!("evdev/{}", layout_controller.backend_name());
    let current_layout = layout_controller
        .current_layout()
        .unwrap_or(Layout::EnUs.clone());
    let device_refs: Vec<&Device> = devices.iter().map(|d| &d.device).collect();
    let injector = UinputInjector::from_devices(&device_refs)?;

    // T4.1: наблюдатель смены активного окна (X11) — сброс токена по фокусу
    // и опционально switch_to_en_on_focus.
    let focus_changed = Arc::new(AtomicBool::new(false));
    spawn_focus_watcher(focus_changed.clone(), stop.clone());

    // 5 failures threshold, 60 s idle timeout (a short idle window would flag
    // false positives when the user is simply not typing)
    let health = BackendHealth::new(5, 60000);

    {
        let mut guard = app.lock();
        guard.set_backend(backend_name.clone(), preferred_mode);
        guard.active_layout = current_layout.clone();
        guard.last_error = None;
    }

    let (sender, receiver) = mpsc::channel();
    let queue = EventQueue::new(sender);
    let pending_batches = queue.pending_batches.clone();
    // K6 (a): тот же счётчик press'ов, что инкрементируют ридеры, уходит в
    // RuntimeState бэкенд-цикла (замеры до решения и перед инъекцией).
    let press_counter = queue.physical_press_counter.clone();
    // The recovery supervisor holds an EventQueue clone (a live sender), so
    // the channel never fully disconnects and reader threads can be respawned
    // into the running loop.
    let recovery = DeviceRecovery::new(backend_config, stop.clone(), queue.clone());
    for input_device in devices.drain(..) {
        spawn_reader_thread(input_device, queue.clone(), stop.clone(), grab_devices);
    }
    // Passive mouse monitoring: clicks act as word boundaries (Caramba
    // parity). Missing or unreadable mice degrade silently.
    spawn_mouse_readers(queue.clone(), stop.clone());
    drop(queue);

    thread::spawn(move || {
        info!(
            "interactive backend started: {backend_name} (capture: {})",
            if grab_devices { "grab" } else { "passive" }
        );
        let mut state =
            RuntimeState::with_focus_tracking(current_layout, focus_changed, press_counter);
        state.passive_capture = !grab_devices;
        let mut injector = injector;
        if let Err(error) = run_backend_loop(
            app.clone(),
            receiver,
            pending_batches,
            stop,
            &mut *layout_controller,
            &mut injector,
            &mut state,
            &health,
            Some(&recovery),
            !grab_devices,
        ) {
            error!("interactive backend failed: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
        }
    });

    Ok(())
}

fn spawn_x11_capture_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let backend_config = { app.lock().config.backend.clone() };
    let mut layout_controller =
        create_layout_controller(BackendMode::X11Capture, Some(&backend_config));
    let backend_name = format!("x11-capture/{}", layout_controller.backend_name());
    let current_layout = layout_controller
        .current_layout()
        .unwrap_or(Layout::EnUs.clone());
    let mut injector = X11TestInjector::new().context("failed to create X11 XTest injector")?;

    // T4.1: наблюдатель смены активного окна (X11) — сброс токена по фокусу
    // и опционально switch_to_en_on_focus.
    let focus_changed = Arc::new(AtomicBool::new(false));
    spawn_focus_watcher(focus_changed.clone(), stop.clone());

    // 5 failures threshold, 60 s idle timeout (a short idle window would flag
    // false positives when the user is simply not typing)
    let health = BackendHealth::new(5, 60000);

    {
        let mut guard = app.lock();
        guard.set_backend(backend_name.clone(), BackendMode::X11Capture);
        guard.active_layout = current_layout.clone();
        guard.last_error = None;
    }

    let raw_receiver =
        myswitcher_platform::spawn_x11_capture_thread(X11CaptureConfig { stop: stop.clone() })
            .context("failed to start X11 RECORD capture thread")?;

    let (sender, receiver) = mpsc::channel();
    let queue = EventQueue::new(sender);
    let pending_batches = queue.pending_batches.clone();
    let press_counter = queue.physical_press_counter.clone();
    thread::spawn(move || {
        while let Ok(batch) = raw_receiver.recv() {
            // K6 (a): как evdev-ридеры — счётчик press'ов двигается до
            // постановки батча в очередь.
            queue.count_presses(&batch);
            if !queue.send_batch(batch) {
                break;
            }
        }
    });

    thread::spawn(move || {
        info!("X11 capture backend started: {backend_name} (capture: passive)");
        let mut state =
            RuntimeState::with_focus_tracking(current_layout, focus_changed, press_counter);
        // X11 RECORD пассивен по построению: ввод не изымается, системный
        // аккорд Alt+Shift переключает раскладку сам.
        state.passive_capture = true;
        if let Err(error) = run_backend_loop(
            app.clone(),
            receiver,
            pending_batches,
            stop,
            &mut *layout_controller,
            &mut injector,
            &mut state,
            &health,
            None,
            true,
        ) {
            error!("X11 capture backend failed: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
        }
    });

    Ok(())
}

/// T4.1: поток-наблюдатель смены активного окна. Событие приходит из
/// крейта platform (X11 PropertyNotify `_NET_ACTIVE_WINDOW`) и только
/// выставляет общий флаг; потребление — в интерактивном бэкенд-цикле
/// (`consume_focus_change`), где доступны и RuntimeState с токеном, и
/// LayoutController. Wayland событие фокуса не предоставляет — там
/// наблюдатель не запускается (ограничение задокументировано в
/// `myswitcher_platform::capabilities` и README).
fn spawn_focus_watcher(focus_changed: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    if detect_session_type() != SessionType::X11 {
        debug!("window focus tracking is unavailable outside X11 sessions");
        return;
    }
    match myswitcher_platform::spawn_active_window_watcher(stop, move |_| {
        focus_changed.store(true, Ordering::Relaxed);
    }) {
        Ok(()) => info!("X11 active window watcher spawned"),
        Err(error) => warn!("active window focus tracking unavailable: {error:#}"),
    }
}

fn spawn_layout_only_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
    degraded_mode: bool,
) -> Result<()> {
    let backend_config = { app.lock().config.backend.clone() };
    let layout_controller = create_layout_controller(preferred_mode, Some(&backend_config));
    let raw_backend_name = layout_controller.backend_name().to_string();
    let backend_name = if degraded_mode {
        format!("degraded/{raw_backend_name}")
    } else {
        raw_backend_name
    };
    let current_layout = layout_controller
        .current_layout()
        .unwrap_or(Layout::EnUs.clone());

    {
        let mut guard = app.lock();
        guard.set_backend(backend_name.clone(), preferred_mode);
        guard.active_layout = current_layout;
        guard.last_error = None;
    }

    thread::spawn(move || {
        info!("layout-only backend started: {backend_name}");
        let mut consecutive_errors = 0u32;

        while !stop.load(Ordering::Relaxed) {
            match layout_controller.current_layout() {
                Ok(layout) => {
                    consecutive_errors = 0;
                    let mut guard = app.lock();
                    if guard.active_layout != layout {
                        guard.active_layout = layout;
                        guard.mark_runtime_dirty();
                    }
                    guard.last_error = None;
                }
                Err(error) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors == 1 || consecutive_errors % 10 == 0 {
                        warn!("layout-only backend read failed: {error:#}");
                    }
                    app.lock().last_error = Some(error.to_string());
                }
            }

            thread::sleep(Duration::from_millis(750));
        }

        info!("layout-only backend stopped: {backend_name}");
    });

    Ok(())
}

// 9 параметров — состояние цикла бэкенда (приложение, приёмник, счётчик
// непрочитанных батчей, стоп-флаг, контроллер раскладки, инжектор,
// runtime-состояние, здоровье, восстановление): все живут одним жизненным
// циклом потока, группировка в структуру усложнила бы код без пользы.
#[allow(clippy::too_many_arguments)]
fn run_backend_loop<I: Injector>(
    app: Arc<Mutex<DaemonApp>>,
    receiver: mpsc::Receiver<ReaderMessage>,
    pending_batches: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut I,
    state: &mut RuntimeState,
    health: &BackendHealth,
    recovery: Option<&DeviceRecovery>,
    passive_capture: bool,
) -> Result<()> {
    let mut backoff = RecoveryBackoff::new();
    // Set when a reader thread reports an error or exits, cleared once a
    // recovery attempt actually re-grabs at least one device.
    let mut reader_died = false;

    while !stop.load(Ordering::Relaxed) {
        // Check backend health before processing. Real device recovery
        // (re-enumeration + re-grab) runs for the evdev backend after actual
        // failures; a merely idle backend (event timeout without failures)
        // only gets its counters reset.
        if backoff.ready(Instant::now()) {
            let unhealthy = !health.is_healthy();
            let respawn_warranted = recovery.is_some()
                && (reader_died || (unhealthy && health.failure_threshold_reached()));
            match recovery {
                Some(recovery) if respawn_warranted => match recovery.respawn_readers() {
                    Ok(count) if count > 0 => {
                        reader_died = false;
                        health.attempt_recovery(true);
                        backoff.reset();
                        info!(
                            "backend recovery re-enumerated and re-grabbed {count} keyboard device(s)"
                        );
                        app.lock().last_error = None;
                    }
                    // Every enumerated keyboard is still held by a live reader
                    // or absent (e.g. unplugged): retry after the backoff.
                    Ok(_) => {
                        let delay = backoff.schedule_next(Instant::now());
                        debug!("device recovery found nothing to re-grab; retrying in {delay:?}");
                    }
                    Err(error) => {
                        health.attempt_recovery(false);
                        let delay = backoff.schedule_next(Instant::now());
                        warn!("device recovery failed: {error:#}; retrying in {delay:?}");
                        app.lock().last_error = Some(format!("device recovery failed: {error}"));
                    }
                },
                _ if unhealthy => {
                    // K1 (честный исход): «нездоровье» по одному idle-таймауту
                    // (пользователь просто не печатает дольше 60 с) — не отказ
                    // бэкенда: recovery не зовём и last_error не пишем,
                    // счётчики сбросит первый же ввод. Действия — только при
                    // достигнутом пороге подряд идущих отказов.
                    if health.failure_threshold_reached() && health.attempt_recovery(true) {
                        info!("backend recovery successful");
                        let mut guard = app.lock();
                        guard.last_error =
                            Some("Backend was unhealthy, recovery attempted".to_string());
                    }
                }
                _ => {}
            }
        }

        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(ReaderMessage::Batch(events)) => {
                // Mark success on receiving events
                health.mark_success();
                consume_pending_batch(&pending_batches);

                let batch_len = events.len();
                for (index, event) in events.into_iter().enumerate() {
                    // K1: снапшот непрочитанных событий ввода перед обработкой
                    // каждого события: остаток текущего батча + батчи, ещё не
                    // забранные циклом из канала.
                    state.pending_events =
                        (batch_len - index - 1) + pending_batches.load(Ordering::Acquire);
                    // Ошибка обработки одного события (упавший инжект, DBus)
                    // не должна убивать цикл: в grab-режиме мёртвый цикл при
                    // живых ридерах останавливал ввод всей системы (сессия
                    // 2026-11-06). Токен сбрасывается — продолжаем со следующим.
                    let outcome =
                        handle_event(app.clone(), layout_controller, injector, state, event);
                    let should_forward = match outcome {
                        Ok(should_forward) => should_forward,
                        Err(error) => {
                            warn!("event handling failed, token reset: {error:#}");
                            app.lock().last_error = Some(format!("event handling failed: {error}"));
                            state.clear_token();
                            state.cancel_shift_gestures();
                            false
                        }
                    };
                    // В пассивном режиме ввод и так доходит до системы:
                    // переигрывать событие не нужно (и некорректно — оно бы
                    // дублировалось). Forward нужен только в grab-режиме.
                    if should_forward && !passive_capture {
                        if let Err(error) = forward_event(injector, event) {
                            warn!("failed to forward event: {error}");
                        }
                    }
                }
            }
            Ok(ReaderMessage::Error(message)) => {
                // Mark failure on error
                health.mark_failure();
                reader_died = true;
                warn!("{message}");
                app.lock().last_error = Some(message);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // T4.1: смена активного окна, пришедшая в простое, сбрасывает
                // токен ДО ожидающего жеста одиночного тапа — иначе
                // конвертация ушла бы в новое окно.
                // Ошибки здесь (DBus/X11) не убивают цикл: warn + продолжаем.
                if let Err(error) = consume_focus_change(&app, layout_controller, state) {
                    warn!("focus-change handling failed: {error:#}");
                }
                // T3.3: в простое опрашиваем окно одиночного тапа Shift —
                // жест конвертирует последнее слово, не дожидаясь следующего
                // события (следующий ввод уже не отменит распознанный жест).
                if let Err(error) = poll_single_shift_expiry(
                    &app,
                    layout_controller,
                    injector,
                    state,
                    Instant::now(),
                ) {
                    warn!("single-shift expiry handling failed: {error:#}");
                }
                // K1: на тишине (нет непрочитанных батчей) исполняется
                // автозамена, отложенная с границы слова из-за продолжавшегося
                // набора; любое новое событие ввода отменяет её в handle_event.
                if let Err(error) = execute_deferred_replacement(
                    &app,
                    layout_controller,
                    injector,
                    state,
                    &pending_batches,
                ) {
                    warn!("deferred replacement handling failed: {error:#}");
                }
                // Check health on timeout to detect stale backend
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                health.mark_failure();
                reader_died = true;
                if recovery.is_none() {
                    bail!("all physical keyboard reader threads exited")
                }
                // Unreachable while the recovery supervisor holds a sender
                // clone; pause instead of spinning on a dead channel anyway.
                thread::sleep(Duration::from_millis(250));
            }
        }
    }

    Ok(())
}

fn handle_event(
    app: Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: PlatformInputEvent,
) -> Result<bool> {
    // T4.1: смена активного окна — граница слова: токен, контекст окна и
    // ожидающие жесты Shift сбрасываются до обработки события и до жеста
    // одиночного тапа (иначе конвертация ушла бы в новое окно).
    consume_focus_change(&app, layout_controller, state)?;

    // K1: отложенная с границы автозамена отменяется любым новым вводом
    // (нажатие/автоповтор клавиши или клик мыши): курсор мог сместиться, и
    // backspaces отложенной замены стёрли бы чужой текст. Отпускания клавиш
    // курсор не двигают — жест не отменяют.
    if state.pending_replacement.is_some() && event_moves_cursor(&event) {
        debug!("deferred boundary replacement cancelled: new input arrived");
        state.pending_replacement = None;
    }

    // T3.3: жест одиночного тапа Shift с истёкшим окном конвертирует слово
    // ДО обработки нового события: событие после окна (буква следующего
    // слова, второй тап, клик) не должно ни отменить уже распознанный жест,
    // ни изменить токен до конвертации.
    poll_single_shift_expiry(&app, layout_controller, injector, state, Instant::now())?;

    // Caramba parity: a mouse button press is a word boundary — the current
    // token and its context are fully reset (like navigation keys). Mouse
    // events are never re-injected, so they are not forwarded either.
    if let PlatformInputEvent::MousePress { .. } = event {
        state.clear_token();
        // Клик мыши между тапами — тоже ввод: отменяет незавершённый
        // DoubleShift (T1.5) и одиночный тап (T3.3).
        state.cancel_shift_gestures();
        return Ok(false);
    }
    if matches!(event, PlatformInputEvent::MouseRelease { .. }) {
        // K12 (a): завершение drag'а/клика — маркер активности выделения
        // (selection считается активным, только пока этот маркер самое
        // свежее событие ввода и не старше SELECTION_FRESHNESS_WINDOW).
        state.note_mouse_drag_end(Instant::now());
        return Ok(false);
    }

    // Count every press-phase event (presses and auto-repeats) processed by
    // the daemon, regardless of whether it is later consumed by a hotkey.
    if event.is_press() {
        app.lock().stats.record_keystrokes(1);
    }

    let Some(key) = event.key() else {
        return Ok(false);
    };
    // K12 (a): клавиатурная активность (не-модификаторное нажатие/автоповтор)
    // делает выделение неактивным: набор после drag'а означает, что
    // пользователь уже печатает, и primary selection — чужой старый текст.
    // Модификаторы не считаются: тапы Shift самого жеста DoubleShift не
    // должны «состарить» выделение, которое жест конвертирует.
    if event.is_press() && !is_modifier_key(key) {
        state.note_keyboard_press(Instant::now());
    }
    let value: i32 = if event.is_press() { 1 } else { 0 };
    state.modifiers.update(key, value);

    if state.consume_suppressed_release(key, value) {
        return Ok(false);
    }

    let (hotkeys, splitshift_timings, features) = {
        let guard = app.lock();
        (
            guard.hotkeys.clone(),
            SplitShiftTimings::from_config(&guard.config.hotkeys.timings),
            guard.config.features,
        )
    };

    // DoubleShift (T1.5): Shift обслуживается стейт-машиной. Нажатия Shift с
    // зажатым Ctrl/Alt/Meta — это модификаторные комбо (Alt+Shift и т.п.), а
    // не тапы: они не заводят жест и не отменяют его через ветку хоткеев ниже.
    // K15: features.double_shift_enabled = false выключает жест целиком —
    // стейт-машины (DoubleShift и одиночный тап) Shift не получают вовсе,
    // клавиша ведёт себя как обычный модификатор.
    if features.double_shift_enabled
        && hotkeys.convert_last_word.is_double_shift()
        && matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT)
        && !state.modifiers.has_blocking_modifier()
    {
        let phase = match event {
            PlatformInputEvent::KeyPress { .. } => KeyPhase::Press,
            PlatformInputEvent::KeyRepeat { .. } => KeyPhase::Repeat,
            PlatformInputEvent::KeyRelease { .. } => KeyPhase::Release,
            PlatformInputEvent::MousePress { .. } | PlatformInputEvent::MouseRelease { .. } => {
                unreachable!("mouse events are filtered out by event.key() above")
            }
        };
        // K12 (a): один now для решения жеста и проверки свежести выделения.
        let now = Instant::now();
        if state.check_double_shift(phase, now, &splitshift_timings) {
            info!("DoubleShift detected, triggering last word conversion");
            // Конфликт с одиночным тапом (T3.3) — в пользу двойного: двойной
            // детект видит оба тапа и срабатывает на нажатии второго, ждущий
            // истечения окна одиночный жест отменяется.
            state.cancel_single_shift();
            state.mark_consumed_releases([key]);
            // K10 (паритет Caramba): жест над выделением конвертирует
            // выделение. Чтение primary selection — БЕЗ мьютекса DaemonApp
            // (T3 (b): сначала selection, потом лок; в момент жеста лока нет —
            // тайминги/флаги сняты копией выше). Внешний подпроцесс
            // (xclip/xsel/wl-paste) ограничен существующим таймаутом 500 мс
            // (DEFAULT_SELECTION_TIMEOUT_MS) — дольше не блокирует.
            //
            // K12 (a): primary selection хранится в системе вечно после
            // любого выделения ЛКМ, поэтому чтение выполняется только при
            // АКТИВНОМ (свежем) выделении — завершение drag'а самое свежее
            // событие ввода и не старше SELECTION_FRESHNESS_WINDOW. Несвежее
            // выделение не читается вовсе (жест уходит в слово без
            // 500-мс подпроцесса). Флаг выключен — чтения не происходит.
            let selection = if features.doubleshift_selection && state.selection_input_active(now) {
                let reader = state.doubleshift_selection_reader;
                match reader() {
                    Ok(Some(selection)) => Some(selection),
                    Ok(None) => {
                        debug!("DoubleShift: primary selection is empty, converting last word");
                        None
                    }
                    Err(error) => {
                        // Бэкенда нет (NotAvailable) или чтение не удалось —
                        // жест не должен теряться: откат к последнему слову.
                        debug!(
                            "DoubleShift: selection read failed ({error}), converting last word"
                        );
                        None
                    }
                }
            } else {
                if features.doubleshift_selection {
                    debug!(
                        "DoubleShift: primary selection is not active (no fresh mouse drag), \
                         converting last word"
                    );
                }
                None
            };
            // Выбор пути — чистая функция от (selection_len, flag):
            // непустой selection — ConvertSelection-путь, иначе — слово.
            if let Some(selection) = selection.filter(|text| {
                doubleshift_uses_selection_path(text.len(), features.doubleshift_selection)
            }) {
                // Жест разрядил токен-ситуацию: буфер слова сбрасывается,
                // следующий набор начнётся с чистого токена (контекст слова
                // уже не соответствует позиции курсора после замены
                // выделения).
                state.clear_token();
                convert_prepared_selection(&app, layout_controller, injector, state, &selection)?;
                // Событие жеста поглощено в любом исходе — ввод не
                // переадресуется приложению.
                return Ok(false);
            }
            trigger_last_word_conversion(&app, layout_controller, injector, state, "DoubleShift")?;
            return Ok(false);
        }
        // Одиночный тап (T3.3, Д4): тапы Shift кормят вторую стейт-машину
        // при включённом features.singleshift. Жест срабатывает только при
        // истечении окна без второго тапа (poll_single_shift_expiry); второй
        // тап в окне распознаётся двойным выше и отменяет одиночный, чужие
        // клавиши и клики отменяют его через cancel_shift_gestures.
        if features.singleshift {
            state.track_single_shift(phase, Instant::now(), splitshift_timings.hold_cancel);
        }
    }

    if value == 0 {
        return Ok(true);
    }

    // Любая другая клавиша между тапами отменяет DoubleShift (T1.5) и
    // одиночный тап (T3.3): токен и позиция курсора меняются.
    if !matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT) {
        state.cancel_shift_gestures();
    }

    if let Some((action, consumed_keys)) = hotkeys.action_for_press(key, state.hotkey_modifiers()) {
        // Пассивный захват: ввод не изымается, системный аккорд (Alt+Shift)
        // переключает раскладку сам — демону дублировать переключение нельзя,
        // иначе раскладка прыгает дважды (net-zero/хаос). Остальные действия
        // (конвертация слова/выделения, тумблер) инжекцией не конфликтуют.
        if action == HotkeyAction::SwitchLayout && state.passive_capture {
            return Ok(true);
        }
        state.mark_consumed_releases(consumed_keys);
        // Сработавший хоткей (в том числе комбо на Shift) отменяет
        // незавершённый DoubleShift (T1.5) и одиночный тап (T3.3).
        state.cancel_shift_gestures();
        execute_hotkey_action(&app, action, layout_controller, injector, state, key)?;
        return Ok(false);
    }

    if state.modifiers.has_blocking_modifier() {
        state.clear_token();
        return Ok(true);
    }

    if key == Key::KEY_BACKSPACE {
        if let Some(feedback) = state.take_recent_false_positive() {
            let mut guard = app.lock();
            guard.observe_false_positive_feedback(&feedback.typed_token, &feedback.decision);
        }
        state.pop_token_char();
        return Ok(true);
    }

    if is_editing_or_navigation_key(key) {
        state.clear_token();
        return Ok(true);
    }

    let token_layout = if state.token.is_empty() {
        state.capture_window_context();
        // T3 (a): начало нового токена — раскладка из TTL-кэша, если свежая
        // (аудит C1: внешний вызов не на каждое нажатие буквы).
        sync_layout(state, layout_controller, &app, LayoutPollMode::Cached)?
    } else {
        // T1.6 (c), паритет Caramba: если в середине слова раскладка сменилась
        // внешне (системный свитч мимо демона), слово набрано в двух
        // раскладках — конвертировать его целиком нельзя, токен сбрасывается.
        // Текущая клавиша переадресуется приложению; новое слово начнётся со
        // следующей буквы уже в фактически активной раскладке.
        // T3 (a): как и в начале токена — из TTL-кэша; фактический свитч
        // внутри TTL-окна всё равно будет пойман ре-опросом перед заменой.
        let current_layout = sync_layout(state, layout_controller, &app, LayoutPollMode::Cached)?;
        if current_layout != state.token_layout {
            debug!(
                "layout changed externally mid-token ({} -> {}); resetting token",
                state.token_layout.as_code(),
                current_layout.as_code()
            );
            state.clear_token();
            return Ok(true);
        }
        state.token_layout.clone()
    };

    let Some(ch) = myswitcher_platform::key_to_char(
        token_layout.clone(),
        key,
        state.modifiers.shift,
        state.modifiers.caps_lock,
    ) else {
        // Тапы Shift (кандидаты DoubleShift) не сбрасывают буфер токена:
        // жест конвертирует слово, набранное до жеста (T1.5). Shift —
        // модификатор, а не символьная клавиша. Остальные клавиши вне
        // KEYMAP по-прежнему разрывают текущее слово.
        let shift_tap = hotkeys.convert_last_word.is_double_shift()
            && matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT);
        if !shift_tap {
            state.clear_token();
        }
        return Ok(true);
    };

    // K2 (паритет Caramba, граница по клавише): KEY_COMMA/KEY_DOT/
    // KEY_SEMICOLON дают в EN-раскладке ',', '.', ';' — is_boundary резал
    // по ним токен, хотя те же физические клавиши в RU дают буквы
    // «б» «ю» «ж». Если клавиша в другой раскладке буквенная, токен НЕ
    // режется: символ дописывается как есть (латиницей), и на следующей
    // настоящей границе remap_token превратит «f,f;eh» в «абажур». Для
    // RU-токена правило симметрично (клавиши, буквенные в другой раскладке,
    // границей не служат). Прочие клавиши (пробел, enter, сдвинутые
    // ':' '<' '>', знаки цифрового ряда) и сторонние раскладки (Other) —
    // граница как раньше.
    let other_layout = if token_layout == Layout::EnUs || token_layout == Layout::Ru {
        token_layout.opposite()
    } else {
        // KEYMAP моделирует только пару EN/RU: для Other «другой» раскладкой
        // остаётся сама раскладка токена — вывод в ней совпадает с символом,
        // и is_boundary_key вырождается в прежнее is_boundary(ch).
        token_layout.clone()
    };
    let boundary = is_boundary_key(key, ch, other_layout);
    state.token_layout = token_layout;

    if boundary {
        if state.token.is_empty() {
            return Ok(true);
        }

        // T3 (a): перед принятием решения о Replace — всегда ре-опрос
        // раскладки (аудит C1): буквы пути идут по TTL-кэшу, и внешний
        // системный свитч, случившийся внутри TTL-окна, здесь ещё не виден.
        // Замена стирает и перепечатывает текст — выполняется только по
        // фактически активной раскладке; расхождение — тот же гейт T1.6 (c):
        // слово набрано в двух раскладках, конвертировать целиком нельзя.
        let actual_layout = sync_layout(state, layout_controller, &app, LayoutPollMode::Force)?;
        if actual_layout != state.token_layout {
            debug!(
                "layout changed externally before boundary ({} -> {}); resetting token",
                state.token_layout.as_code(),
                actual_layout.as_code()
            );
            state.clear_token();
            return Ok(true);
        }

        // T5.1: буфер токена изымается вместо clone() — на границе слова нет
        // лишней аллокации; ёмкость буфера возвращается в состояние в конце
        // ветки (restore_token_buffer) и переиспользуется следующим словом.
        let token = state.take_token();
        // T1.6 (b), паритет Caramba (FUN_140318510): завершающий '-' не входит
        // в слово — конвертируется токен без него. Сам дефис остаётся на
        // экране: он входит в область стирания (original_token) и дописывается
        // за заменой.
        let (word, hyphen_suffix) = split_trailing_hyphen(&token);
        if word.is_empty() {
            // Токен состоял из одних дефисов — слова нет, конвертировать нечего.
            state.restore_token_buffer(token);
            return Ok(true);
        }

        // K6 (b): замер счётчика press'ов ДО решения — всё, что ридер успел
        // забрать к этому моменту, в замер входит; всё, что придёт после,
        // выявится дельтой в replace_last_token (ReplacementRaced).
        let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);

        let (decision, replace_on_enter, timings) = {
            let mut guard = app.lock();
            // T4.2: тайминги — с учётом профиля приложения активного окна;
            // снимаются ДО decision_context_take, который забирает
            // token_window без клонирования строк (T5.1).
            let timings = SwitchTimings::for_window(&guard.config, state.token_window.as_ref());
            let decision = guard.process_token(
                word,
                state.decision_context_take(state.token_layout.clone(), false),
            );
            (decision, guard.config.engine.replace_on_enter, timings)
        };

        let should_replace = matches!(decision.action, DecisionAction::Replace)
            && boundary_supports_replace(ch, replace_on_enter);

        if should_replace {
            let replacement = decision
                .replacement
                .clone()
                .ok_or_else(|| anyhow!("replace decision without replacement payload"))?;
            let replacement = format!("{replacement}{hyphen_suffix}");
            let target_layout = decision
                .target_layout
                .clone()
                .unwrap_or_else(|| state.token_layout.clone());

            // K1: за событием-границей уже стоят непрочитанные события ввода
            // (пользователь продолжает набор) — инъекция замены (backspaces +
            // перенабор) перемешалась бы с его вводом. Замена откладывается
            // до ближайшей тишины: сейчас ввод не трогаем вообще, граница
            // переадресуется приложению как обычно.
            if state.pending_events > 0 {
                debug!(
                    "boundary replacement deferred: {} unread input events behind the boundary",
                    state.pending_events
                );
                state.pending_replacement = Some(DeferredReplacement {
                    original_token: token.clone(),
                    boundary: ch,
                    word: word.to_string(),
                    replacement,
                    target_layout: target_layout.clone(),
                    token_layout: state.token_layout.clone(),
                    timings,
                    decision,
                });
                state.restore_token_buffer(token);
                return Ok(true);
            }

            match replace_last_token(ReplaceParams {
                injector,
                layout_controller,
                original_token: &token,
                boundary: Some(ch),
                replacement: &replacement,
                target_layout: target_layout.clone(),
                // K12c: регистр инъекции — по LED-факту CapsLock (fallback
                // tracked), а не по tracked-модели.
                caps_lock: effective_injection_caps_lock(state),
                suppressor: &state.suppressor,
                timings,
                physical_press_counter: &state.physical_press_counter,
                press_counter_at_decision,
                // K12 (b): граница слова — auto-путь, гонка откладывает
                // замену.
                race_policy: RacePolicy::Defer,
            }) {
                Err(error) if error.is::<InjectionSuppressed>() => {
                    // K1 (честный исход): инъекция подавлена suppress-окном —
                    // ничего не введено. Ни звука, ни уведомления, ни
                    // remember_auto_correction, ни обновления active_layout —
                    // замены на экране нет.
                    warn!("auto-replacement of '{word}' not performed: injection suppressed");
                }
                Err(error) if error.is::<ReplacementRaced>() => {
                    // K6 (b): в окне между решением и инъекцией пришёл новый
                    // ввод — инъекция не выполнялась вовсе, side-эффектов нет.
                    // Токен-буфер пуст (take_token), продолжающийся набор
                    // начнётся с чистого буфера; замена повторится на
                    // следующей границе, когда решение примется заново.
                    warn!("auto-replacement of '{word}' deferred: typing raced the injection window ({error})");
                }
                Err(error) => {
                    let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                    let mut guard = app.lock();
                    guard.last_error = Some(error.to_string());
                    guard.active_layout = state.token_layout.clone();
                    if verify_exhausted {
                        guard.stats.record_backend_failure();
                    }
                }
                Ok(()) => {
                    // T3 (a): после switch_to кэш раскладки = целевая; она
                    // подтверждена реальными опросами verify-петли
                    // (switch_layout_verified).
                    state.refresh_layout_cache(target_layout.clone());
                    let mut guard = app.lock();
                    guard.active_layout = target_layout.clone();
                    guard.last_error = None;
                    guard.mark_runtime_dirty();
                    // T2.6: звук сопровождает автозамену (spawn detached, ошибки
                    // воспроизведения — тихо в last_error).
                    guard.play_switch_sound();
                    // K4: popup-уведомление — только для ручных конвертаций
                    // (execute_hotkey_action); авто-замены проходят без
                    // уведомлений.
                    // T5.1: decision перемещается без clone() — клон уносил
                    // explanation со всеми кандидатами. remember хранит решение
                    // для false-positive фидбека по backspace.
                    state.remember_auto_correction(word.to_string(), decision);
                }
            }
        }

        state.restore_token_buffer(token);
        return Ok(true);
    }

    state.token.push(ch);
    Ok(true)
}

fn execute_hotkey_action(
    app: &Arc<Mutex<DaemonApp>>,
    action: crate::hotkeys::HotkeyAction,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    _key: Key,
) -> Result<()> {
    match action {
        crate::hotkeys::HotkeyAction::ConvertLastWord => {
            trigger_last_word_conversion(app, layout_controller, injector, state, "hotkey")
        }
        crate::hotkeys::HotkeyAction::ConvertSelection => {
            info!("Selection conversion hotkey pressed");
            // T3 (b): clipboard-подпроцессы — ВНЕ мьютекса DaemonApp.
            // Фаза 1: чтение выделения (xclip/xsel/wl-paste, до 500 мс) без лока.
            let selection = match selected_text::capture_selection_text() {
                Ok(Some(selection)) => selection,
                Ok(None) => return Ok(()),
                Err(error) => {
                    warn!("Failed to read selected text: {}", error);
                    let mut guard = app.lock();
                    guard.last_error = Some(format!("Selected text conversion failed: {}", error));
                    return Ok(());
                }
            };

            // Фазы 2-4 и инъекция: общий с DoubleShift-над-выделением путь
            // (K10).
            convert_prepared_selection(app, layout_controller, injector, state, &selection)
        }
        crate::hotkeys::HotkeyAction::ToggleAuto => {
            let enabled = {
                let mut guard = app.lock();
                guard.toggle_auto_switch()
            };
            info!("auto-switch toggled via hotkey: {}", enabled);
            state.clear_token();
            Ok(())
        }
        crate::hotkeys::HotkeyAction::SwitchLayout => {
            let current_layout = {
                let guard = app.lock();
                guard.active_layout.clone()
            };
            let next_layout = layout_controller
                .current_layout()
                .unwrap_or(current_layout)
                .opposite();
            layout_controller.switch_to(next_layout.clone())?;
            // T3 (a): после switch_to кэш = целевая раскладка (optimistic, как
            // и active_layout: verify-петли в этом пути нет).
            state.refresh_layout_cache(next_layout.clone());
            let mut guard = app.lock();
            guard.switch_layout_state(next_layout.clone());
            guard.last_error = None;
            state.clear_token();
            info!("layout switched via hotkey to {}", next_layout.as_code());
            Ok(())
        }
    }
}

/// K10: выбор пути завершённого жеста DoubleShift — чистая функция от длины
/// прочитанного primary selection и флага `features.doubleshift_selection`:
/// - флаг выключен — всегда конвертация последнего слова (само чтение
///   selection гейтится флагом и свежестью выделения на месте вызова и не
///   выполняется вовсе);
/// - флаг включён + непустой selection — ConvertSelection-путь (жест «над
///   выделением», паритет Caramba);
/// - флаг включён + пустой selection, ошибка чтения или неактивное
///   (несвежее) выделение — конвертация последнего слова.
fn doubleshift_uses_selection_path(selection_len: usize, doubleshift_selection: bool) -> bool {
    doubleshift_selection && selection_len > 0
}

/// K12 (a): окно активности выделения. Primary selection в системе хранится
/// вечно после любого выделения ЛКМ, поэтому сам по себе непустой selection
/// ничего не говорит о жесте DoubleShift — он может быть недельной давности.
/// Выделение считается активным только если завершение mouse-drag'а — самое
/// свежее из трекинговых событий ввода и прошло меньше этого окна с его
/// момента.
const SELECTION_FRESHNESS_WINDOW: Duration = Duration::from_secs(2);

/// K12 (a): активность выделения по свежести ввода — чистая функция.
/// Активно ТОЛЬКО если `mouse_drag_end` зафиксирован, отстоит от `now`
/// меньше чем на `window` и является самым свежим событием ввода из
/// трекинговых (позже последнего клавиатурного нажатия).
fn selection_input_active(
    mouse_drag_end: Option<Instant>,
    last_keyboard_press: Option<Instant>,
    now: Instant,
    window: Duration,
) -> bool {
    let Some(drag_end) = mouse_drag_end else {
        return false;
    };
    if drag_end > now || now.duration_since(drag_end) >= window {
        return false;
    }
    match last_keyboard_press {
        Some(keyboard_press) => drag_end > keyboard_press,
        None => true,
    }
}

/// K12 (a): клавиша-модификатор (Shift/Ctrl/Alt/Meta, левый или правый).
/// Модификаторы не являются набором текста: их нажатия не делают выделение
/// неактивным. Критично для Shift — сам жест DoubleShift состоит из тапов
/// Shift, и если бы они считались клавиатурной активностью, выделение стало
/// бы «несвежим» к моменту срабатывания жеста.
fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::KEY_LEFTSHIFT
            | Key::KEY_RIGHTSHIFT
            | Key::KEY_LEFTCTRL
            | Key::KEY_RIGHTCTRL
            | Key::KEY_LEFTALT
            | Key::KEY_RIGHTALT
            | Key::KEY_LEFTMETA
            | Key::KEY_RIGHTMETA
    )
}

/// K10: ConvertSelection-путь для уже прочитанного выделения — фазы 2-4
/// сценария `execute_hotkey_action::ConvertSelection` (T3 (b)), общие с
/// жестом DoubleShift над выделением: решение движка и тайминги профиля
/// окна — под мьютексом DaemonApp (быстрые in-memory шаги), запись буферов
/// обмена — вне мьютекса (внешние подпроцессы), learning/stats — под
/// мьютексом, затем инъекция замены [`replace_selected_text`]. Чтение
/// выделения (фаза 1, внешний подпроцесс до 500 мс) выполняет вызывающая
/// сторона БЕЗ мьютекса.
fn convert_prepared_selection(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    selection: &str,
) -> Result<()> {
    // T4.2: контекст активного окна для профиля таймингов. Токена
    // (и state.token_window) при конвертации выделения может не быть,
    // а selection-путь использует для решения то же окно.
    // Захват выполняется здесь — вне мьютекса DaemonApp (T3 (b)).
    let window = capture_active_window_context();

    // Фаза 2: решение движка и тайминги профиля окна — быстрые
    // in-memory шаги под локом.
    let (planned, timings) = {
        let mut guard = app.lock();
        let timings = SwitchTimings::for_window(&guard.config, window.as_ref());
        let planned = selected_text::decide_selected_text(&mut guard, selection, window);
        (planned, timings)
    };

    // Фаза 3: запись primary selection — подпроцесс вне лока. CLIPBOARD
    // находится во владении paste-пути замены (K12a): тот сохраняет старый
    // текст, записывает replacement и восстанавливает старое после вставки;
    // перманентная запись CLIPBOARD здесь стёрла бы сохраняемый «старый»
    // буфер.
    let buffers = (planned.replacement != selection)
        .then(|| selected_text::store_selection_text(&planned.replacement));

    // Фаза 4: learning/stats под локом; при неудаче записи primary selection
    // manual correction в learning не пишется (T3 (f)).
    {
        let mut guard = app.lock();
        selected_text::commit_selected_text_conversion(
            &mut guard,
            selection,
            &planned.replacement,
            planned.target_layout.clone(),
            &planned.decision,
            buffers.as_ref(),
        );
    }

    if planned.replacement != selection {
        // K12a: production-clipboard для paste-пути; недоступный буфер —
        // fallback на посимвольную инжекцию внутри replace_selected_text.
        let clipboard = selected_text::PlatformPasteClipboard;
        if let Err(error) = replace_selected_text(
            injector,
            layout_controller,
            &planned.replacement,
            planned.target_layout,
            // K12c: LED-факт CapsLock приоритетнее tracked-модели.
            effective_injection_caps_lock(state),
            &state.suppressor,
            timings,
            &clipboard,
        ) {
            if error.is::<InjectionSuppressed>() {
                // K1 (честный исход): инъекция подавлена — текст
                // не заменён, ошибки в last_error не пишем.
                warn!("selected text replacement not performed: injection suppressed");
            } else {
                warn!("Failed to inject selected text replacement: {}", error);
                let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                let mut guard = app.lock();
                guard.last_error = Some(format!("Selected text injection failed: {}", error));
                if verify_exhausted {
                    guard.stats.record_backend_failure();
                }
            }
        }
    }
    Ok(())
}

fn trigger_last_word_conversion(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    source: &str,
) -> Result<()> {
    info!("{source} triggered last-word conversion");
    let token = state.token.clone();
    let token_layout = state.token_layout.clone();

    if token.is_empty() {
        info!("conversion hotkey pressed but token buffer is empty");
        return Ok(());
    }

    // T1.6 (b), паритет Caramba: завершающий '-' не входит в слово и при
    // ручной конвертации — конвертируется слово, дефис остаётся на экране.
    let (word, hyphen_suffix) = split_trailing_hyphen(&token);
    if word.is_empty() {
        state.clear_token();
        return Ok(());
    }

    // K6 (b): замер счётчика press'ов до решения (handle_convert_last_word):
    // триггер (тап Shift/хоткей) посчитан ридером раньше и в замер входит.
    // K12 (b): для manual-пути дельта к моменту инъекции замену НЕ отменяет
    // ([`RacePolicy::Proceed`]) — она только логируется в debug; замер
    // сохранён для этого лога.
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);

    let mut guard = app.lock();
    let context = state.decision_context(token_layout.clone(), true);
    // K7: оба пути сюда приходят из ConvertLastWord (DoubleShift-обработчик
    // и hotkey) — ручная конвертация последнего слова форсирует переложение
    // в противоположную раскладку, даже если слово валидно в текущей
    // (иначе DoubleShift не переводит обратно: оукл → jerk → оукл).
    // ConvertSelection этот флаг не ставит.
    let context = DecisionContext {
        force_relayout: true,
        ..context
    };
    // T4.2: тайминги — с учётом профиля приложения активного окна.
    let timings = SwitchTimings::for_window(&guard.config, state.token_window.as_ref());
    match guard.handle_convert_last_word(word, context) {
        Ok(result) => {
            if result.replacement != word {
                info!("Converted '{}' -> '{}'", word, result.replacement);
                let replacement = format!("{}{}", result.replacement, hyphen_suffix);
                drop(guard);
                if let Err(error) = replace_last_token(ReplaceParams {
                    injector,
                    layout_controller,
                    original_token: &token,
                    boundary: None,
                    replacement: &replacement,
                    target_layout: result.target_layout.clone(),
                    // K12c: LED-факт CapsLock приоритетнее tracked-модели.
                    caps_lock: effective_injection_caps_lock(state),
                    suppressor: &state.suppressor,
                    timings,
                    physical_press_counter: &state.physical_press_counter,
                    press_counter_at_decision,
                    // K12 (b): manual-путь (DoubleShift/hotkey) не откладывается
                    // ReplacementRaced-гейтом — пользователь запросил жест
                    // явно, батч-инъекция делает окно гонки микро-.
                    race_policy: RacePolicy::Proceed,
                }) {
                    if error.is::<InjectionSuppressed>() {
                        // K1 (честный исход): инъекция подавлена — ничего не
                        // введено, замена не выполнена. Слова-обучение и
                        // уведомления нет; токен сохраняется — попытку можно
                        // повторить.
                        warn!("manual replacement of '{word}' not performed: injection suppressed");
                    } else {
                        warn!("Failed to inject replacement: {}", error);
                        let verify_exhausted =
                            error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                        let mut guard = app.lock();
                        guard.last_error = Some(format!("Injection failed: {}", error));
                        if verify_exhausted {
                            guard.stats.record_backend_failure();
                        }
                    }
                } else {
                    // T3 (a): после switch_to кэш = подтверждённая целевая
                    // раскладка (verify-петля switch_layout_verified).
                    state.refresh_layout_cache(result.target_layout.clone());
                    let mut guard = app.lock();
                    guard.observe_manual_correction(
                        &result.original,
                        &result.replacement,
                        result.target_layout.clone(),
                        &result.decision,
                    );
                    guard.last_error = None;
                    // K4: popup-уведомление сопровождает ТОЛЬКО ручную
                    // конвертацию (DecisionReason::ManualRequest в решении);
                    // авто-замены проходят без уведомлений. Путь user-rules
                    // вставляет только UserRule — ручная конвертация по
                    // пользовательскому правилу остаётся без попапа (намеренно
                    // следуем предикату из задачи).
                    if result
                        .decision
                        .reasons
                        .iter()
                        .any(|reason| matches!(reason, DecisionReason::ManualRequest))
                    {
                        guard.notify_switch(
                            &result.original,
                            &result.replacement,
                            &token_layout,
                            &result.target_layout,
                        );
                    }
                    state.clear_token();
                }
            }
        }
        Err(error) => {
            warn!("Failed to convert last word: {}", error);
            guard.last_error = Some(format!("Last word conversion failed: {}", error));
        }
    }

    Ok(())
}

/// T3.3 (Д4): конвертация последнего слова одиночным тапом Shift — слово
/// переносится в противоположную раскладку механикой replace_last_token
/// (target = opposite(active_layout), здесь token_layout — раскладка, в
/// которой набрано слово).
///
/// Допущение Д4 (docs/myswitcher-refactor-plan.md): семантика одиночного
/// тапа в Caramba реверсом не восстановлена. В отличие от ConvertLastWord
/// движок решений не участвует: переключается именно раскладка слова
/// (посимвольный remap), даже если словарь считает слово корректным в
/// текущей раскладке. Флаг features.singleshift (default off) выключает
/// жест целиком.
fn trigger_single_shift_conversion(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
) -> Result<()> {
    let token = state.token.clone();
    if token.is_empty() {
        debug!("singleshift triggered but token buffer is empty");
        return Ok(());
    }

    // T1.6 (b), как при ручной конвертации: завершающий '-' не входит в
    // слово (remap переносит дефис сам в себя, разделяем для единообразия).
    let (word, hyphen_suffix) = split_trailing_hyphen(&token);
    if word.is_empty() {
        state.clear_token();
        return Ok(());
    }

    let token_layout = state.token_layout.clone();
    let target_layout = token_layout.opposite();
    let replacement = format!(
        "{}{}",
        remap_token(word, target_layout.clone()),
        hyphen_suffix
    );
    if replacement == token {
        // Слово уже выглядит как в целевой раскладке (цифры, уже нужный
        // скрипт): менять нечего, лишнюю смену раскладки системы не делаем.
        debug!(
            "singleshift: '{}' is identical in {} — nothing to convert",
            token,
            target_layout.as_code()
        );
        return Ok(());
    }

    info!(
        "Singleshift: converting '{}' -> '{}' ({} -> {})",
        token,
        replacement,
        token_layout.as_code(),
        target_layout.as_code()
    );
    // K6 (b): замер счётчика press'ов до инъекции — сам тап-триггер посчитан
    // ридером раньше и в замер входит; новый набор после тапа выявится
    // дельтой и отменит замену.
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);
    let timings = {
        let guard = app.lock();
        // T4.2: тайминги — с учётом профиля приложения активного окна.
        SwitchTimings::for_window(&guard.config, state.token_window.as_ref())
    };
    if let Err(error) = replace_last_token(ReplaceParams {
        injector,
        layout_controller,
        original_token: &token,
        boundary: None,
        replacement: &replacement,
        target_layout: target_layout.clone(),
        // K12c: LED-факт CapsLock приоритетнее tracked-модели.
        caps_lock: effective_injection_caps_lock(state),
        suppressor: &state.suppressor,
        timings,
        physical_press_counter: &state.physical_press_counter,
        press_counter_at_decision,
        // K12 (b): singleshift — отдельный жест (Д4), вне скоупа manual-политики
        // K12b (она задана для DoubleShift/hotkey): прежнее отложение.
        race_policy: RacePolicy::Defer,
    }) {
        if error.is::<InjectionSuppressed>() {
            // K1 (честный исход): инъекция подавлена — замена не выполнена,
            // активная раскладка не обновляется; токен сохраняется.
            warn!("singleshift replacement not performed: injection suppressed");
        } else if error.is::<ReplacementRaced>() {
            // K6 (b): набор продолжился сразу после тапа — инъекция не
            // выполнялась; токен сохранён, жест можно повторить.
            warn!(
                "singleshift replacement not performed: typing raced the injection window ({error})"
            );
        } else {
            warn!("Failed to inject singleshift replacement: {}", error);
            let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
            let mut guard = app.lock();
            guard.last_error = Some(format!("Singleshift injection failed: {}", error));
            if verify_exhausted {
                guard.stats.record_backend_failure();
            }
        }
    } else {
        // T3 (a): после switch_to кэш = подтверждённая целевая раскладка.
        state.refresh_layout_cache(target_layout.clone());
        let mut guard = app.lock();
        guard.active_layout = target_layout;
        guard.last_error = None;
        state.clear_token();
    }

    Ok(())
}

/// Опрос жеста одиночного тапа (T3.3): вызывается из цикла бэкенда (тик
/// простоя) и перед обработкой каждого события. Конвертирует последнее
/// слово, когда окно `features.singleshift_window_ms` истекло после
/// завершённого тапа без второго тапа и других клавиш. Конфиг читается
/// только при незавершённом жесте; флаг, выключенный между тапом и
/// истечением окна (ReloadConfig), сбрасывает жест.
fn poll_single_shift_expiry(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    now: Instant,
) -> Result<()> {
    if !state.single_shift_awaiting_expiry() {
        return Ok(());
    }
    let (enabled, window) = {
        let guard = app.lock();
        let features = guard.config.features;
        (
            features.singleshift,
            Duration::from_millis(features.singleshift_window_ms),
        )
    };
    if !enabled {
        state.cancel_single_shift();
        return Ok(());
    }
    if state.take_single_shift_expired(now, window) {
        trigger_single_shift_conversion(app, layout_controller, injector, state)?;
    }
    Ok(())
}

/// K1: исполнение автозамены, отложенной с границы слова. Вызывается из
/// бэкенд-цикла на тике простоя (и доступно тестам): замена выполняется,
/// только когда канал не содержит непрочитанных батчей; K6 (b): дополнительно
/// счётчик press'ов замеряется непосредственно перед инъекцией — press,
/// забранный ридером в микро-окне после проверки канала, отложит замену ещё
/// на тик. Успех даёт те же side-эффекты, что и незамедленная автозамена
/// (active_layout, звук, remember_auto_correction); подавление инъекции и
/// гонка оставляют замену в ожидании следующего тика, прочие сбои пишутся
/// в last_error.
fn execute_deferred_replacement(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    pending_batches: &AtomicUsize,
) -> Result<()> {
    if state.pending_replacement.is_none() {
        return Ok(());
    }
    // В канале ещё стоят батчи — ввод продолжается, ждём тишину.
    if pending_batches.load(Ordering::Acquire) > 0 {
        return Ok(());
    }
    let deferred = state.pending_replacement.take().expect("checked above");

    // K6 (b): замер непосредственно перед исполнением — ридер мог забрать
    // новые press'ы в микро-окне после проверки pending_batches (счётчик
    // двигается ДО постановки батча в очередь). Дельта отменит инъекцию,
    // замена останется в ожидании.
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);

    match replace_last_token(ReplaceParams {
        injector,
        layout_controller,
        original_token: &deferred.original_token,
        boundary: Some(deferred.boundary),
        replacement: &deferred.replacement,
        target_layout: deferred.target_layout.clone(),
        // K12c: LED-факт снимается в момент исполнения (отложенная замена
        // ждёт тишины неограниченно долго); fallback — tracked-модель. Любая
        // клавиша в окне ожидания отменяет замену (event_moves_cursor),
        // поэтому tracked-снапшот границы не может быть свежее текущего.
        caps_lock: effective_injection_caps_lock(state),
        suppressor: &state.suppressor,
        timings: deferred.timings,
        physical_press_counter: &state.physical_press_counter,
        press_counter_at_decision,
        // K12 (b): исполнение отложенной замены — auto-путь, гонка
        // возвращает замену в ожидание.
        race_policy: RacePolicy::Defer,
    }) {
        Ok(()) => {
            // T3 (a): после switch_to кэш = подтверждённая целевая раскладка.
            state.refresh_layout_cache(deferred.target_layout.clone());
            let mut guard = app.lock();
            guard.active_layout = deferred.target_layout.clone();
            guard.last_error = None;
            guard.mark_runtime_dirty();
            guard.play_switch_sound();
            // K4: уведомления у авто-замен нет — попап сопровождает только
            // ручные конвертации (execute_hotkey_action).
            state.remember_auto_correction(deferred.word.clone(), deferred.decision);
        }
        Err(error) if error.is::<InjectionSuppressed>() => {
            warn!("deferred replacement not performed yet: injection suppressed");
            // Suppress-окно истекает само: оставляем замену на следующий
            // тик тишины.
            state.pending_replacement = Some(deferred);
        }
        Err(error) if error.is::<ReplacementRaced>() => {
            warn!("deferred replacement postponed: typing raced the injection window ({error})");
            // Набор продолжился: возврат в ожидание. Пришедшие события
            // обработает цикл — первое из них отменит замену (handle_event),
            // тишина — исполнит её.
            state.pending_replacement = Some(deferred);
        }
        Err(error) => {
            let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
            guard.active_layout = deferred.token_layout.clone();
            if verify_exhausted {
                guard.stats.record_backend_failure();
            }
        }
    }

    Ok(())
}

/// K1: двигает ли событие курсор приложения — то есть отменяет ли оно
/// отложенную с границы автозамену (backspaces ушли бы в чужой текст).
/// Нажатие/автоповтор клавиши или клик мыши — да; отпускание — нет.
/// Правило сознательно консервативно: модификаторы без движения курсора
/// тоже отменяют отложенную замену, ложный отказ дешевле ложной порчи текста.
fn event_moves_cursor(event: &PlatformInputEvent) -> bool {
    match event {
        PlatformInputEvent::MousePress { .. } => true,
        PlatformInputEvent::MouseRelease { .. } => false,
        key_event => key_event.is_press(),
    }
}

/// T4.1 (паритет Caramba #8/#23): событие «сменилось активное окно»
/// (WinEventHook FOREGROUND в Caramba). Набранное слово сбрасывается
/// целиком — токен, контекст окна и ожидающие завершения жесты Shift,
/// чтобы конвертация слова из прежнего окна не ушла в новое. При
/// `features.switch_to_en_on_focus` активная раскладка принудительно
/// возвращается на EnUs: раскладку нельзя тащить из окна в окно.
/// Ошибки запроса/переключения раскладки не фатальны — пишутся в
/// `last_error`, как в других точках переключения.
fn consume_focus_change(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    state: &mut RuntimeState,
) -> Result<()> {
    if !state.take_focus_changed() {
        return Ok(());
    }

    info!("active window changed: resetting token buffer");
    state.clear_token();
    state.cancel_shift_gestures();
    // K1: отложенная с границы автозамена стирала бы текст уже в НОВОМ окне —
    // смена активного окна отменяет её.
    state.pending_replacement = None;

    let switch_to_en = {
        let guard = app.lock();
        guard.config.features.switch_to_en_on_focus
    };
    if !switch_to_en {
        return Ok(());
    }

    // Уже в EN — лишнюю смену раскладки системы не делаем; если запрос
    // раскладки недоступен, переключаем всё равно (best effort).
    if let Ok(layout) = layout_controller.current_layout() {
        if layout == Layout::EnUs {
            return Ok(());
        }
    }
    info!("switch_to_en_on_focus: switching layout to EnUs");
    match layout_controller.switch_to(Layout::EnUs.clone()) {
        Ok(()) => {
            // T3 (a): после switch_to кэш = целевая раскладка (optimistic).
            state.refresh_layout_cache(Layout::EnUs);
            let mut guard = app.lock();
            guard.switch_layout_state(Layout::EnUs);
            guard.last_error = None;
        }
        Err(error) => {
            warn!("switch_to_en_on_focus failed: {error:#}");
            app.lock().last_error = Some(format!("switch_to_en_on_focus failed: {error}"));
        }
    }
    Ok(())
}

/// K12c: фактический CapsLock для инъекции замены. LED-факт физических
/// клавиатур ([`RuntimeState::caps_lock_probe`] →
/// `myswitcher_platform::query_physical_caps_lock`, EVIOCGLED) приоритетнее
/// tracked-модели (`ModifierState::caps_lock`): системные хоткеи и
/// композитор переключают CapsLock мимо KEY_CAPSLOCK-событий, и инжект по
/// рассинхрону даёт «все буквы заглавные» (или наоборот). Факт недоступен
/// (unit-среда, нет прав на /dev/input) — fallback tracked.
fn effective_injection_caps_lock(state: &RuntimeState) -> bool {
    myswitcher_platform::effective_caps_lock(state.modifiers.caps_lock, (state.caps_lock_probe)())
}

/// Parameters for replace_last_token operation
struct ReplaceParams<'a> {
    injector: &'a mut dyn Injector,
    layout_controller: &'a mut dyn LayoutController,
    original_token: &'a str,
    boundary: Option<char>,
    replacement: &'a str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &'a InjectionSuppressor,
    timings: SwitchTimings,
    /// K6 (a): общий с ридерами счётчик физических press-событий.
    physical_press_counter: &'a AtomicU64,
    /// K6 (b): замер счётчика, снятый вызывающим кодом ДО принятия решения
    /// (до process_token/engine). Дельта к моменту инъекции — ввод, пришедший
    /// в окне между решением и стиранием.
    press_counter_at_decision: u64,
    /// K12 (b): политика гейта гонки — auto-путь откладывает замену
    /// ([`ReplacementRaced`]), manual-путь (DoubleShift/hotkey) выполняет
    /// её немедленно с debug-логом.
    race_policy: RacePolicy,
}

/// K1: автозамена, отложенная с границы слова. В момент границы за событием
/// уже стояли непрочитанные события ввода — инъекция (backspaces + перенабор)
/// перемешалась бы с набираемым текстом. Исполняется бэкенд-циклом на ближайшей
/// тишине (`execute_deferred_replacement`); любое новое событие ввода (нажатие
/// клавиши, клик) или смена окна отменяет её — курсор мог сместиться.
#[derive(Debug)]
struct DeferredReplacement {
    /// Слово с хвостом (включая срезанный дефис) — область стирания.
    original_token: String,
    /// Граничный символ (участвует в стирании и перенаборе).
    boundary: char,
    /// Слово без хвостового дефиса — для remember_auto_correction.
    word: String,
    /// Замена с возвращённым дефисом, без границы.
    replacement: String,
    target_layout: Layout,
    /// Раскладка, в которой набрано слово: возвращается в active_layout при
    /// сбое замены (зеркало поведения границы).
    token_layout: Layout,
    timings: SwitchTimings,
    /// Решение движка: уходит в remember_auto_correction для false-positive
    /// фидбека по backspace.
    decision: Decision,
}

/// Шаги verify-поллинга `current_layout` после `switch_to` (T3 (d), мс):
/// растущий интервал 10→25→50 мс вместо фиксированных 10 мс. На успешном
/// свитче петля выходит после первого опроса (он выполняется сразу); при
/// неуспехе композитор обычно применяет раскладку за первые десятки мс,
/// а каждый тик — внешний вызов (DBus roundtrip на KDE, 2 спавна gsettings
/// на GNOME — аудит C16).
const LAYOUT_VERIFY_POLL_STEPS_MS: [u64; 3] = [10, 25, 50];

/// Задержка перед `step`-м повторным опросом verify-петли: 10, 25, 50 мс,
/// дальше — 50 мс до дедлайна.
fn verify_poll_delay(step: usize) -> Duration {
    let index = step.min(LAYOUT_VERIFY_POLL_STEPS_MS.len() - 1);
    Duration::from_millis(LAYOUT_VERIFY_POLL_STEPS_MS[index])
}

/// Задержки инъекции и verify-параметры смены раскладки — копия секции
/// `[engine.timings]` в типах времени выполнения.
#[derive(Debug, Clone, Copy)]
struct SwitchTimings {
    layout_activation_to_backspaces: Duration,
    backspaces_to_retyping: Duration,
    per_char_delay: Duration,
    verify_timeout: Duration,
    num_retries: u32,
    retry_delay: Duration,
}

impl SwitchTimings {
    fn from_config(timings: &EngineTimings) -> Self {
        Self {
            layout_activation_to_backspaces: Duration::from_millis(
                timings.layout_activation_to_backspaces_ms,
            ),
            backspaces_to_retyping: Duration::from_millis(timings.backspaces_to_retyping_ms),
            per_char_delay: Duration::from_millis(timings.per_char_delay_ms),
            verify_timeout: Duration::from_millis(timings.layout_switch_verify_timeout_ms),
            num_retries: timings.layout_switch_num_retries,
            retry_delay: Duration::from_millis(timings.layout_switch_retry_delay_ms),
        }
    }

    /// T4.2: тайминги replace-пути для активного окна. Подходящий профиль
    /// `app_profiles` (матч — подстрока window_class/app_name, lowercase)
    /// переопределяет задержку инъекции (`injection_delay_ms` →
    /// `per_char_delay`) и задержку смены раскладки (`layout_switch_delay_ms`
    /// → `layout_activation_to_backspaces`); остальные тайминги и окна без
    /// профиля берутся из глобального `[engine.timings]`.
    fn for_window(config: &AppConfig, window: Option<&ActiveWindowContext>) -> Self {
        let mut timings = Self::from_config(&config.engine.timings);
        let profile = config.matching_app_profile(
            window.and_then(|item| item.window_class.as_deref()),
            window.and_then(|item| item.app_name.as_deref()),
        );
        if let Some(profile) = profile {
            debug!(
                "app profile '{}' matched: injection_delay={}ms, layout_switch_delay={}ms",
                profile.r#match, profile.injection_delay_ms, profile.layout_switch_delay_ms
            );
            timings.layout_activation_to_backspaces =
                Duration::from_millis(profile.layout_switch_delay_ms);
            timings.per_char_delay = Duration::from_millis(profile.injection_delay_ms);
        }
        timings
    }
}

/// Исчерпаны все попытки подтвердить смену раскладки (verify-поллинг T1.4).
/// Отдельный тип — чтобы места вызова замены отличали эту ошибку от прочих
/// и учитывали её в `stats.backend_failures`; замена при этом отменяется.
#[derive(Debug)]
struct LayoutVerifyExhausted {
    target: String,
    reason: String,
}

impl std::fmt::Display for LayoutVerifyExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "layout switch to {} was not confirmed after all retries ({})",
            self.target, self.reason
        )
    }
}

impl std::error::Error for LayoutVerifyExhausted {}

/// K1 (честный исход инъекции): `safe_inject_text` вернул `Ok(false)` —
/// инъекция подавлена suppress-окном (предыдущая инъекция ещё не отыгралась),
/// текст не введён, замена не выполнена. Отдельный тип — чтобы вызывающий код
/// отличал подавление от реального сбоя: никаких side-эффектов (звук,
/// уведомление, обучение, active_layout) подавленная замена не порождает.
#[derive(Debug)]
struct InjectionSuppressed;

impl std::fmt::Display for InjectionSuppressed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "injection was suppressed by the suppressor window; replacement not performed"
        )
    }
}

impl std::error::Error for InjectionSuppressed {}

/// K12 (b): политика гейта гонки press'ов (K6 (b)) для [`replace_last_token`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RacePolicy {
    /// Auto-путь (граница слова, отложенная замена): пришедшие press'ы
    /// откладывают замену целиком ([`ReplacementRaced`]) — инъекция
    /// перемешалась бы с продолжающимся набором, решение принимается заново
    /// на следующей границе/тишине.
    Defer,
    /// Manual-путь (DoubleShift, хоткей ConvertLastWord): пользователь
    /// запросил конвертацию явным жестом — замена выполняется немедленно
    /// даже при пришедших press'ах (батч-инъекция делает окно гонки
    /// микро-); дельта только логируется в debug.
    Proceed,
}

/// K6 (b): между решением о замене и инъекцией ридер успел забрать новые
/// press-события — пользователь продолжает набор. Восстановить пришедшие
/// символы невозможно (их содержание демону неизвестно), а инъекция
/// (backspaces + перенабор) перемешалась бы с его вводом: замена откладывается
/// ЦЕЛИКОМ — ничего не введено («busy»), side-эффектов нет. Решение будет
/// принято заново на следующей границе слова по свежему токен-буферу;
/// для отложенной с границы замены отмена означает возврат в ожидание тишины.
/// Отдельный тип — чтобы вызывающий код отличал гонку от реального сбоя
/// (ср. [`InjectionSuppressed`]).
///
/// K12 (b): действует только для auto-пути ([`RacePolicy::Defer`]); manual
/// ([`RacePolicy::Proceed`]) выполняется немедленно, пришедшие press'ы —
/// только debug-лог.
#[derive(Debug)]
struct ReplacementRaced {
    /// Сколько press-событий пришло в окне замены.
    arrived: u64,
}

impl std::fmt::Display for ReplacementRaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{arrived} physical press(es) arrived during the replacement window; replacement deferred",
            arrived = self.arrived
        )
    }
}

impl std::error::Error for ReplacementRaced {}

/// Смена раскладки с подтверждением и ретраями (T1.4, parity Caramba #20):
/// после `switch_to` опрашивать `current_layout` с растущим шагом 10→25→50 мс
/// (T3 (d)) до дедлайна `verify_timeout`; если целевая раскладка не
/// подтвердилась — повторять
/// `switch_to` ещё `num_retries` раз с паузой `retry_delay`. Исчерпание
/// попыток — ошибка [`LayoutVerifyExhausted`]: замена не выполняется.
fn switch_layout_verified(
    layout_controller: &mut dyn LayoutController,
    target: &Layout,
    timings: &SwitchTimings,
) -> Result<()> {
    let attempts = timings.num_retries.saturating_add(1);
    let mut last_reason = String::from("no attempt was made");

    for attempt in 1..=attempts {
        if attempt > 1 {
            thread::sleep(timings.retry_delay);
        }

        if let Err(error) = layout_controller.switch_to(target.clone()) {
            last_reason = format!("switch_to failed: {error:#}");
            warn!(
                "layout switch attempt {attempt}/{attempts} to {} failed: {error:#}",
                target.as_code()
            );
            continue;
        }

        if let Some(reason) = poll_layout_until(layout_controller, target, timings.verify_timeout) {
            last_reason = reason;
            warn!(
                "layout switch to {} not confirmed within {:?} (attempt {attempt}/{attempts})",
                target.as_code(),
                timings.verify_timeout
            );
            continue;
        }

        return Ok(());
    }

    Err(anyhow!(LayoutVerifyExhausted {
        target: target.as_code(),
        reason: last_reason,
    }))
}

/// Опрашивает `current_layout` до дедлайна `timeout` с растущим шагом
/// 10→25→50 мс (T3 (d)). `None` — целевая раскладка подтверждена; `Some` —
/// описание последнего расхождения (ошибка чтения раскладки трактуется как
/// «ещё не сменилась»).
fn poll_layout_until(
    layout_controller: &dyn LayoutController,
    target: &Layout,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut step = 0usize;
    loop {
        let mismatch = match layout_controller.current_layout() {
            Ok(current) if current == *target => return None,
            Ok(current) => format!("active layout is {}", current.as_code()),
            Err(error) => format!("layout read failed: {error:#}"),
        };
        if Instant::now() >= deadline {
            return Some(mismatch);
        }
        thread::sleep(verify_poll_delay(step));
        step += 1;
    }
}

/// Заменяет последний токен (и, при наличии, его граничный символ) на
/// `replacement`: раскладка сначала подтверждается (verify + ретраи, T1.4),
/// затем backspace отправляется только до общего префикса старого и нового
/// текста, перенабирается только хвост нового текста (паритет Caramba, T1.3).
/// Если раскладку подтвердить не удалось — ошибка, замена не выполняется
/// (ни один backspace/символ не инжектируется).
fn replace_last_token(params: ReplaceParams<'_>) -> Result<()> {
    let ReplaceParams {
        injector,
        layout_controller,
        original_token,
        boundary,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
        timings,
        physical_press_counter,
        press_counter_at_decision,
        race_policy,
    } = params;

    // Область замены: старый текст (токен + граница) и новый (замена + та же
    // граница). Граница участвует в общем сравнении наравне с токеном —
    // отдельного «+1 backspace» для неё больше нет: она стирается и
    // перенабирается, только если осталась за пределами общего префикса.
    let old_chars = original_token.chars().chain(boundary);
    let new_chars = replacement.chars().chain(boundary);
    let prefix_len = old_chars
        .zip(new_chars)
        .take_while(|(old_ch, new_ch)| old_ch == new_ch)
        .count();
    let old_len = original_token.chars().count() + usize::from(boundary.is_some());
    let backspace_count = old_len - prefix_len;
    let retype: String = replacement
        .chars()
        .chain(boundary)
        .skip(prefix_len)
        .collect();

    // Пре-проверка эмитируемости ДО старта инъекции (неподдерживаемый символ
    // должен прервать операцию до первого backspace). Проверяется только
    // перенабираемый хвост — общий префикс уже на экране.
    for ch in retype.chars() {
        if myswitcher_platform::char_to_keystroke(target_layout.clone(), ch, caps_lock).is_none() {
            bail!("cannot emit unsupported character '{ch}'");
        }
    }

    // K6 (b), проверка 1 (до инъекции): ридер успел забрать новые press'ы
    // после замера решения — пользователь продолжает набор в микро-окне
    // между решением и инъекцией. Восстановить пришедшие символы нельзя
    // (их содержание демону неизвестно), инъекция перемешалась бы с набором:
    // по auto-политике замена откладывается целиком ([`ReplacementRaced`]) —
    // ничего не введено, suppress-окно и раскладка не тронуты; решение будет
    // принято заново на следующей границе слова по свежему токен-буферу.
    // Manual-политика (K12 (b)) выполняет замену немедленно.
    check_raced_presses(physical_press_counter, press_counter_at_decision, race_policy)?;

    // Используем safe_inject_text для атомарной проверки и mark.
    // K1 (честный исход): Ok(false) — инъекция подавлена suppress-окном
    // (предыдущая инъекция ещё не отыгралась), текст НЕ введён. Возвращаем
    // отдельный маркер [`InjectionSuppressed`], чтобы вызывающий код отличал
    // это от реального сбоя: ни звука, ни уведомления, ни обучения, ни
    // обновления active_layout — замены на экране нет.
    let injected = myswitcher_platform::injection::safe_inject_text(suppressor, &retype, || {
        // 1. Включить целевую раскладку и дождаться её фактического
        //    подтверждения (verify-поллинг + ретраи, T1.4): перенабор в старой
        //    раскладке недопустим.
        switch_layout_verified(layout_controller, &target_layout, &timings)?;
        thread::sleep(timings.layout_activation_to_backspaces);

        // K6 (b), проверка 2 (перед backspace-фазой): verify-петля и пауза
        // активации раскладки открывают второе окно (десятки мс) — ввод,
        // пришедший в нём, всё ещё можно отозвать без порчи текста. Раскладка
        // к этому моменту уже переключена: отмена оставляет свитч, но ни
        // одного backspace/символа не вводит — цена отложенной замены
        // сознательно принята (свитч повторится на ближайшей тишине).
        // Manual-политика (K12 (b)) выполняет замену немедленно.
        check_raced_presses(physical_press_counter, press_counter_at_decision, race_policy)?;

        // 2. Backspace до общего префикса старого и нового текста — ОДНИМ
        //    батчем (K6 (c)): все пары press/release уходят одним write'ом
        //    uinput, посимвольный per_char_delay стиранию не нужен —
        //    приложение обрабатывает пачку подряд. Пачка делает фазу
        //    стирания почти мгновенной и радикально сужает окно гонки.
        if backspace_count > 0 {
            injector.emit_key_clicks(Key::KEY_BACKSPACE, backspace_count)?;
        }
        thread::sleep(timings.backspaces_to_retyping);

        // 3. Инъекция хвоста замены ОДНИМ батчем (K11): кейстроки собираются
        //    заранее — пре-проверка эмитируемости выше гарантирует, что каждый
        //    символ конвертируется (функция чистая, тех же входов); shift-флаги
        //    вычислены по целевой раскладке и caps-факту. Реализация вводит
        //    пачку одним write'ом (uinput) или посимвольно со встроенными
        //    задержками (X11 — 12 мс/событие в дефолте трейта); per_char_delay
        //    между символами демон больше не вставляет — тайминги конфига
        //    действуют только вокруг фаз (активация→backspaces,
        //    backspaces→перенабор).
        let keystrokes = retype
            .chars()
            .map(|ch| myswitcher_platform::char_to_keystroke(target_layout.clone(), ch, caps_lock))
            .collect::<Option<Vec<_>>>()
            .context("cannot emit unsupported character in retype phase")?;
        injector.emit_keystrokes(&keystrokes)?;

        Ok(())
    })?;
    if !injected {
        return Err(anyhow!(InjectionSuppressed));
    }

    Ok(())
}

/// K6 (b): дельта общего счётчика press-событий с момента замера решения.
/// Ненулевая дельта — между решением и этим моментом ридер забрал новый
/// ввод: по [`RacePolicy::Defer`] инъекция отменяется ошибкой
/// [`ReplacementRaced`], по [`RacePolicy::Proceed`] (K12 (b), manual-путь)
/// замена выполняется немедленно, дельта — только debug-лог.
fn check_raced_presses(
    counter: &AtomicU64,
    press_counter_at_decision: u64,
    policy: RacePolicy,
) -> Result<()> {
    let arrived = counter
        .load(Ordering::Acquire)
        .saturating_sub(press_counter_at_decision);
    if arrived == 0 {
        return Ok(());
    }
    match policy {
        RacePolicy::Defer => bail!(ReplacementRaced { arrived }),
        RacePolicy::Proceed => {
            debug!(
                "manual replacement proceeds despite {arrived} press(es) in the injection window \
                 (K12b: user requested the gesture explicitly)"
            );
            Ok(())
        }
    }
}

/// K12a (паритет Caramba paste_text_action, «печать поверх выделения без
/// стирания»): замена выделения paste-буферным путём — сохранить старый
/// CLIPBOARD → записать replacement в буфер → подтвердить смену раскладки →
/// инжект Ctrl+V одним батчем → асинхронно восстановить старый буфер
/// (~300 мс — дать приложению вставить). Посимвольная инжекция («печать
/// поверх выделения») остаётся fallback'ом, когда буфер обмена недоступен
/// ([`PasteClipboard::stage`] вернул Err): она печатает текст кейстроками,
/// поэтому требует эмиссии каждого символа целевой раскладкой.
///
/// Параметры `caps_lock`/`target_layout` значимы только для fallback-пути;
/// paste-путь не набирает символы и переносит текст любого содержания.
#[allow(clippy::too_many_arguments)]
fn replace_selected_text(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    clipboard: &dyn selected_text::PasteClipboard,
) -> Result<()> {
    match clipboard.stage(replacement) {
        Ok(saved) => {
            // K1 (честный исход): как в replace_last_token — Ok(false) от
            // safe_inject_text означает «текст не введён»; возвращаем маркер
            // [`InjectionSuppressed`] вместо мнимого успеха.
            let injected =
                myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
                    // Порядок K12a: буфер уже подготовлен (stage ДО этого
                    // замыкания), затем подтверждённое переключение раскладки
                    // (T1.4), затем батч Ctrl+V.
                    switch_layout_verified(layout_controller, &target_layout, &timings)?;
                    thread::sleep(timings.layout_activation_to_backspaces);

                    injector.emit_ctrl_v()
                });
            // Восстановление буфера — в ЛЮБОМ исходе paste-пути: приложение
            // либо вставило replacement (старый текст больше не нужен в
            // буфере), либо вставка не состоялась (подавление/ошибка) —
            // старый текст обязан вернуться.
            clipboard.restore(saved);
            if !injected? {
                return Err(anyhow!(InjectionSuppressed));
            }
            Ok(())
        }
        Err(error) => {
            debug!(
                "paste path unavailable ({error}); falling back to per-char injection of the selected text"
            );
            replace_selected_text_per_char(
                injector,
                layout_controller,
                replacement,
                target_layout,
                caps_lock,
                suppressor,
                timings,
            )
        }
    }
}

/// K12a: посимвольный fallback замены выделения — прежнее поведение до
/// paste-пути (печать поверх выделения без его стирания). Используется,
/// когда буфер обмена недоступен.
fn replace_selected_text_per_char(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
) -> Result<()> {
    // Пре-проверка emitability всех символов ДО старта инъекции (как в
    // replace_last_token): неподдерживаемый символ должен прервать операцию
    // до того, как будет напечатана хотя бы часть текста.
    for ch in replacement.chars() {
        if myswitcher_platform::char_to_keystroke(target_layout.clone(), ch, caps_lock).is_none() {
            bail!("cannot emit unsupported character '{ch}'");
        }
    }
    // K1 (честный исход): как в replace_last_token — Ok(false) от
    // safe_inject_text означает «текст не введён»; возвращаем маркер
    // [`InjectionSuppressed`] вместо мнимого успеха.
    let injected =
        myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
            // Подтверждённое переключение раскладки до любого ввода (T1.4):
            // текст инжектируется только в фактически активной целевой раскладке.
            switch_layout_verified(layout_controller, &target_layout, &timings)?;
            thread::sleep(timings.layout_activation_to_backspaces);

            for ch in replacement.chars() {
                injector.emit_char(target_layout.clone(), ch, caps_lock)?;
                thread::sleep(timings.per_char_delay);
            }

            Ok(())
        })?;
    if !injected {
        return Err(anyhow!(InjectionSuppressed));
    }

    Ok(())
}

/// T3 (a): TTL кэша раскладки горячего пути (аудит C1). На каждое нажатие
/// буквы `current_layout()` больше не вызывается: DBus roundtrip на KDE,
/// 2 спавна gsettings на GNOME, спавн swaymsg/hyprctl на Wayland —
/// раскладка читается из кэша не дольше этого интервала после реального
/// опроса.
const LAYOUT_CACHE_TTL: Duration = Duration::from_millis(200);

/// T3 (a): режим опроса раскладки для [`sync_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutPollMode {
    /// Кэш, если свежий (TTL [`LAYOUT_CACHE_TTL`]); внешний вызов — только
    /// по истечении TTL или при пустом кэше. Путь букв.
    Cached,
    /// Гарантированный внешний вызов `current_layout()` с обновлением кэша,
    /// даже при свежем кэше. Точки, где раскладка критична для решения:
    /// перед принятием решения о Replace (ветка границы).
    Force,
}

fn sync_layout(
    state: &mut RuntimeState,
    layout_controller: &mut dyn LayoutController,
    app: &Arc<Mutex<DaemonApp>>,
    mode: LayoutPollMode,
) -> Result<Layout> {
    // T3 (a): свежий TTL-кэш отвечает без внешнего вызова и без мьютекса
    // DaemonApp.
    if mode == LayoutPollMode::Cached {
        if let Some(layout) = state.fresh_cached_layout() {
            return Ok(layout);
        }
    }

    // Phase 1: Get fallback value with lock, then release immediately
    // This prevents holding the lock during the backend call to current_layout()
    let fallback_layout = {
        let guard = app.lock();
        guard.active_layout.clone()
    }; // ← Mutex released here

    // Phase 2: Call backend WITHOUT holding the app mutex
    // This prevents deadlock if the backend needs to access shared resources
    let current_layout = layout_controller
        .current_layout()
        .unwrap_or(fallback_layout);

    // T3 (a): результат реального опроса обновляет TTL-кэш.
    state.refresh_layout_cache(current_layout.clone());

    // Phase 3: Update app state with new lock
    app.lock().active_layout = current_layout.clone();

    Ok(current_layout)
}

fn forward_event(injector: &mut dyn Injector, event: PlatformInputEvent) -> Result<()> {
    match event {
        PlatformInputEvent::KeyPress { key } => injector.emit_key_press(key),
        PlatformInputEvent::KeyRelease { key } => injector.emit_key_release(key),
        PlatformInputEvent::KeyRepeat { key } => {
            // Treat repeat as press+release for forwarding
            injector.emit_key_click(key)
        }
        PlatformInputEvent::MousePress { .. } | PlatformInputEvent::MouseRelease { .. } => {
            // The mouse is never replayed: clicks are consumed as word
            // boundaries in handle_event, which returns should_forward=false.
            Ok(())
        }
    }
}

fn discover_keyboard_devices(config: &BackendConfig) -> Result<Vec<InputDevice>> {
    if !config.enable_evdev {
        bail!("evdev backend is disabled in configuration");
    }

    let monitored = config
        .monitored_devices
        .iter()
        .map(|item| item.to_lowercase())
        .collect::<Vec<_>>();

    let mut devices = Vec::new();
    for (path, device) in evdev::enumerate() {
        if !is_keyboard_device(&device) {
            continue;
        }

        let path_string = path.display().to_string();
        let name = device.name().unwrap_or("unknown").to_string();
        let lower_name = name.to_lowercase();
        let lower_path = path_string.to_lowercase();

        // T1.6 (d): собственное uinput-устройство фильтруется, чтобы инъекции
        // не зацикливались; при MYSWITCHER_ACCEPT_TEST_INPUT=1 (аналог
        // CARAMBA_ACCEPT_TEST_INPUT) оно принимается — e2e-тесты заводят ввод
        // в демон через него.
        if myswitcher_platform::is_own_virtual_keyboard(&name, &path_string) {
            continue;
        }

        if !monitored.is_empty()
            && !monitored
                .iter()
                .any(|item| lower_name.contains(item) || lower_path.contains(item))
        {
            continue;
        }

        devices.push(InputDevice {
            name,
            path: path_string,
            device,
            grabbed: false,
        });
    }

    Ok(devices)
}

fn evdev_degraded_mode(config: &BackendConfig, session_type: SessionType) -> Option<BackendMode> {
    match session_type {
        SessionType::Wayland if config.enable_wayland => Some(BackendMode::Wayland),
        SessionType::X11 if config.enable_x11 => Some(BackendMode::X11),
        _ => None,
    }
}

fn is_keyboard_device(device: &Device) -> bool {
    let Some(keys) = device.supported_keys() else {
        return false;
    };

    keys.contains(Key::KEY_A)
        && keys.contains(Key::KEY_Z)
        && keys.contains(Key::KEY_SPACE)
        && keys.contains(Key::KEY_ENTER)
}

/// Passively monitor mouse devices for clicks, which act as word boundaries
/// (Caramba parity). Mice are opened WITHOUT an exclusive grab and are never
/// replayed: readers forward button clicks only. Missing or unreadable
/// devices degrade silently — click boundaries are then simply unavailable.
fn spawn_mouse_readers(queue: EventQueue, stop: Arc<AtomicBool>) {
    let mice = discover_mouse_devices();
    if mice.is_empty() {
        debug!("no readable mouse devices; click-as-word-boundary is unavailable");
        return;
    }
    info!(
        "passively monitoring {} mouse device(s) for clicks",
        mice.len()
    );
    for input_device in mice {
        spawn_mouse_reader_thread(input_device, queue.clone(), stop.clone());
    }
}

/// Enumerate mouse devices for passive click monitoring. A mouse here is an
/// EV_KEY device exposing a physical mouse button. The list is empty when
/// devices are missing or /dev/input is not readable; callers must degrade
/// silently. Combo keyboards-with-mouse are monitored too: a passive read of
/// a device grabbed elsewhere simply delivers no events.
fn discover_mouse_devices() -> Vec<InputDevice> {
    let mut devices = Vec::new();
    for (path, device) in evdev::enumerate() {
        if !is_mouse_device(&device) {
            continue;
        }

        let path_string = path.display().to_string();
        let name = device.name().unwrap_or("unknown").to_string();
        let lower_name = name.to_lowercase();
        let lower_path = path_string.to_lowercase();

        // Never monitor our own virtual devices.
        if lower_name.contains("myswitcher") || lower_path.contains("uinput") {
            continue;
        }

        devices.push(InputDevice {
            name,
            path: path_string,
            device,
            // Deliberately NOT grabbed: the mouse must keep working normally.
            grabbed: false,
        });
    }

    devices
}

/// A mouse for click monitoring: an EV_KEY device exposing at least one
/// physical mouse button (left/middle/right). Wheel and side buttons are
/// ignored downstream; motion-only devices (REL without keys) are excluded.
fn is_mouse_device(device: &Device) -> bool {
    let Some(keys) = device.supported_keys() else {
        return false;
    };
    keys.contains(Key::BTN_LEFT) || keys.contains(Key::BTN_MIDDLE) || keys.contains(Key::BTN_RIGHT)
}

/// Spawn a passive (no-grab) reader thread for a mouse device.
fn spawn_mouse_reader_thread(input_device: InputDevice, queue: EventQueue, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        // No grab() here on purpose: the mouse is neither captured nor
        // replayed, only observed for clicks.
        run_mouse_reader_loop(input_device, &queue, &stop);
    });
}

/// Read events from a mouse device (passively, without grab) until the stop
/// flag is set or reading fails. Only button clicks are forwarded; motion,
/// wheel and side buttons are dropped. A dying mouse must never take the
/// backend down, so errors are logged and the thread exits quietly.
fn run_mouse_reader_loop(mut input_device: InputDevice, queue: &EventQueue, stop: &AtomicBool) {
    info!(
        "monitoring mouse device (passive, no grab): {} ({})",
        input_device.name, input_device.path
    );

    while !stop.load(Ordering::Relaxed) {
        match input_device.device.fetch_events() {
            Ok(events) => {
                let batch: Vec<_> = events
                    .filter_map(|ev| evdev_button_to_platform(&ev))
                    .collect();
                if batch.is_empty() {
                    continue;
                }

                // K6 (a): клик мыши в окне инъекции двигает курсор так же,
                // как нажатие клавиши — счётчик press'ов учитывает и его.
                queue.count_presses(&batch);
                if !queue.send_batch(batch) {
                    break;
                }
            }
            Err(error) => {
                debug!(
                    "stopped monitoring mouse {} ({}): {error}",
                    input_device.name, input_device.path
                );
                break;
            }
        }
    }
}

fn spawn_reader_thread(
    input_device: InputDevice,
    queue: EventQueue,
    stop: Arc<AtomicBool>,
    grab: bool,
) {
    thread::spawn(move || {
        let mut input_device = input_device;
        if grab {
            // Try to grab the device
            if let Err(error) = input_device.device.grab() {
                let _ = queue.send_error(format!(
                    "failed to grab {} ({}): {error}",
                    input_device.name, input_device.path
                ));
                return;
            }

            // Mark as grabbed - Drop will ungrab on any exit (including panic)
            input_device.grabbed = true;
        }

        run_reader_loop(input_device, &queue, &stop);
    });
}

/// Spawn a reader thread for a device already grabbed by
/// [`DeviceRecovery::respawn_readers`]. On exit the path is released from the
/// claimed set so a later recovery can re-grab the device.
fn spawn_respawned_reader(
    input_device: InputDevice,
    claimed: Arc<Mutex<HashSet<String>>>,
    queue: EventQueue,
    stop: Arc<AtomicBool>,
) {
    let path = input_device.path.clone();
    thread::spawn(move || {
        run_reader_loop(input_device, &queue, &stop);
        claimed.lock().remove(&path);
    });
}

/// Read events from a device until the stop flag is set or reading fails.
/// In grab mode (`input_device.grabbed`) dropping `input_device` ungrabs the
/// device on any exit; in passive mode the device is only observed.
fn run_reader_loop(mut input_device: InputDevice, queue: &EventQueue, stop: &AtomicBool) {
    info!(
        "{} keyboard device: {} ({})",
        if input_device.grabbed {
            "grabbed"
        } else {
            "monitoring (passive)"
        },
        input_device.name,
        input_device.path
    );

    while !stop.load(Ordering::Relaxed) {
        match input_device.device.fetch_events() {
            Ok(events) => {
                let batch: Vec<_> = events
                    .filter_map(|ev| myswitcher_platform::evdev_to_platform(&ev))
                    .collect();
                if batch.is_empty() {
                    continue;
                }

                // K6 (a): счётчик press'ов двигается в ридере — до постановки
                // батча в очередь; бэкенд-цикл замеряет его до решения и перед
                // инъекцией (см. RuntimeState::physical_press_counter).
                queue.count_presses(&batch);
                if !queue.send_batch(batch) {
                    break;
                }
            }
            Err(error) => {
                let _ = queue.send_error(format!(
                    "failed to read {} ({}): {error}",
                    input_device.name, input_device.path
                ));
                break;
            }
        }
    }

    // Drop will call ungrab() automatically
}

/// Device-level recovery for the evdev backend.
///
/// Keeps the channel sender alive so reader threads can be respawned into the
/// running backend loop, and re-enumerates + re-grabs keyboards whose reader
/// thread has died (device replug, udev permission change, ...).
struct DeviceRecovery {
    config: BackendConfig,
    stop: Arc<AtomicBool>,
    queue: EventQueue,
    /// Device paths currently held by respawned reader threads; devices in
    /// this set still have a live reader and are skipped by re-enumeration.
    claimed: Arc<Mutex<HashSet<String>>>,
}

impl DeviceRecovery {
    fn new(config: BackendConfig, stop: Arc<AtomicBool>, queue: EventQueue) -> Self {
        Self {
            config,
            stop,
            queue,
            claimed: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Re-enumerate keyboard devices and spawn fresh reader threads for the
    /// devices no live reader holds. Returns the number of newly grabbed
    /// devices (0 = every enumerated keyboard is already being read).
    fn respawn_readers(&self) -> Result<usize> {
        let devices = discover_keyboard_devices(&self.config)?;
        let mut spawned = 0usize;

        for mut input_device in devices {
            if self.claimed.lock().contains(&input_device.path) {
                continue;
            }

            // Grab mode: take the device exclusively here so a device held by
            // a live reader (EVIOCGRAB is exclusive) is skipped instead of
            // failing inside the new thread. Passive mode never grabs.
            if self.config.capture_mode == CaptureMode::Grab {
                if let Err(error) = input_device.device.grab() {
                    debug!(
                        "device recovery: {} ({}) is grabbed elsewhere: {error}",
                        input_device.name, input_device.path
                    );
                    continue;
                }
                input_device.grabbed = true;
            }

            let claimed = Arc::clone(&self.claimed);
            claimed.lock().insert(input_device.path.clone());
            spawn_respawned_reader(input_device, claimed, self.queue.clone(), self.stop.clone());
            spawned += 1;
        }

        Ok(spawned)
    }
}

/// Exponential backoff schedule for device recovery attempts:
/// 1s, 2s, 4s, ... capped at 60s.
struct RecoveryBackoff {
    attempt: u32,
    next_attempt_at: Instant,
}

impl RecoveryBackoff {
    const BASE_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(60);

    fn new() -> Self {
        Self {
            attempt: 0,
            next_attempt_at: Instant::now(),
        }
    }

    /// Whether the next attempt is due at `now`.
    fn ready(&self, now: Instant) -> bool {
        now >= self.next_attempt_at
    }

    /// Schedule the next attempt one step later and return the applied delay.
    fn schedule_next(&mut self, now: Instant) -> Duration {
        let delay = Self::BASE_DELAY
            .saturating_mul(1u32 << self.attempt.min(6))
            .min(Self::MAX_DELAY);
        self.attempt = self.attempt.saturating_add(1);
        self.next_attempt_at = now + delay;
        delay
    }

    /// Restart the schedule from the base delay.
    fn reset(&mut self) {
        self.attempt = 0;
        self.next_attempt_at = Instant::now();
    }
}

/// Поддерживает ли граница автозамену: слово стирается вместе с граничным
/// символом и перенабирается (replace_last_token). '\n' (Enter) поддерживает
/// замену только при включённом engine.replace_on_enter; '\t' — никогда.
fn boundary_supports_replace(ch: char, replace_on_enter: bool) -> bool {
    matches!(ch, ' ' | '.' | ',' | ';' | ':' | '!' | '?' | ')' | '(')
        || (replace_on_enter && ch == '\n')
}

/// Срезает у токена ровно один завершающий '-' (T1.6 (b), паритет Caramba
/// FUN_140318510: `cmp word [...], 0x2d` на последнем символе слова).
/// Возвращает `(слово, срезанный хвост)`: конвертируется слово, а хвост
/// переносится за замену, оставаясь на экране.
fn split_trailing_hyphen(token: &str) -> (&str, &str) {
    match token.strip_suffix('-') {
        Some(word) => (word, "-"),
        None => (token, ""),
    }
}

/// Чёрный список клавиш, разрывающих текущее слово (T1.6 (a), паритет
/// Caramba FUN_140313fd0 — ровно эти VK): навигация (PgUp/PgDn/Home/End/
/// стрелки), Ins/Del, Print, Win (L/R), NumLock/ScrollLock. Нажатие такой
/// клавиши завершает слово: токен сбрасывается без конвертации.
///
/// KEY_ESC в наборе Caramba отсутствует, но сохранён здесь намеренно
/// (решение фазы планирования): ESC и раньше завершал слово, и удаление
/// явной ветки сделало бы это поведение неявным (сброс по промаху KEYMAP).
fn is_editing_or_navigation_key(key: Key) -> bool {
    matches!(
        key,
        Key::KEY_PAGEUP
            | Key::KEY_PAGEDOWN
            | Key::KEY_HOME
            | Key::KEY_END
            | Key::KEY_LEFT
            | Key::KEY_UP
            | Key::KEY_RIGHT
            | Key::KEY_DOWN
            | Key::KEY_INSERT
            | Key::KEY_DELETE
            // VK_PRINT (0x2A); VK_SNAPSHOT (PrintScreen) в списке Caramba
            // отсутствует, поэтому KEY_SYSRQ сюда не входит.
            | Key::KEY_PRINT
            | Key::KEY_LEFTMETA
            | Key::KEY_RIGHTMETA
            | Key::KEY_NUMLOCK
            | Key::KEY_SCROLLLOCK
            | Key::KEY_ESC
    )
}

struct InputDevice {
    name: String,
    path: String,
    device: Device,
    grabbed: bool,
}

impl Drop for InputDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = self.device.ungrab();
        }
    }
}

enum ReaderMessage {
    Batch(Vec<PlatformInputEvent>),
    Error(String),
}

/// Отправная половина канала событий ввода со счётчиком непрочитанных батчей
/// (K1): ридеры инкрементируют счётчик при постановке `ReaderMessage::Batch`
/// в очередь, бэкенд-цикл потребляет батч (`consume_pending_batch`) и пишет
/// снапшот непрочитанных событий в `RuntimeState.pending_events` перед
/// обработкой каждого события. Граница слова при ненулевом снапшоте откладывает
/// автозамену до тишины, чтобы инъекция не перемешалась с набором.
///
/// K6 (a): рядом — общий монотонный счётчик физических press-событий
/// ([`EventQueue::count_presses`]): замер «до решения» и «перед инъекцией»
/// ([`replace_last_token`]) выявляет ввод, пришедший в микро-окне между ними,
/// где снапшот K1 уже не помогает.
#[derive(Clone)]
struct EventQueue {
    sender: mpsc::Sender<ReaderMessage>,
    pending_batches: Arc<AtomicUsize>,
    physical_press_counter: Arc<AtomicU64>,
}

impl EventQueue {
    fn new(sender: mpsc::Sender<ReaderMessage>) -> Self {
        Self {
            sender,
            pending_batches: Arc::new(AtomicUsize::new(0)),
            physical_press_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// K6 (a): инкремент общего счётчика press-событий батча — вызывается
    /// ридерами при каждом fetch до постановки батча в очередь. Считаются
    /// нажатия и автоповторы клавиш (`is_press`) и клики мыши (тоже «press»,
    /// двигающий курсор): любой из них в окне инъекции — повод отложить
    /// замену. Отпускания счётчик не двигают: курсор они не перемещают
    /// (ср. [`event_moves_cursor`]).
    fn count_presses(&self, batch: &[PlatformInputEvent]) {
        let presses = batch
            .iter()
            .filter(|event| {
                event.is_press() || matches!(event, PlatformInputEvent::MousePress { .. })
            })
            .count();
        if presses > 0 {
            self.physical_press_counter
                .fetch_add(presses as u64, Ordering::Release);
        }
    }

    /// Постановка батча в очередь: счётчик инкрементируется до send, чтобы
    /// проверка границы в обработчике не увидела ноль раньше времени.
    /// `false` — приёмник закрыт (цикл останавливается), ридер завершается.
    fn send_batch(&self, batch: Vec<PlatformInputEvent>) -> bool {
        self.pending_batches.fetch_add(1, Ordering::Release);
        self.sender.send(ReaderMessage::Batch(batch)).is_ok()
    }

    fn send_error(&self, message: String) -> bool {
        self.sender.send(ReaderMessage::Error(message)).is_ok()
    }
}

/// K1: потребление одного батча бэкенд-циклом — насыщающий декремент
/// (ридер мог инкрементировать счётчик и умереть до доставки, когда очередь
/// уже исчезла; underflow атомарного счётчика недопустим).
fn consume_pending_batch(counter: &AtomicUsize) {
    let mut observed = counter.load(Ordering::Acquire);
    while observed > 0 {
        match counter.compare_exchange_weak(
            observed,
            observed - 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(current) => observed = current,
        }
    }
}

/// Фаза клавиатурного события для стейт-машины DoubleShift (T1.5): нажатие,
/// автоповтор или отпускание. Различение важно, потому что `is_press()`
/// считает автоповтор нажатием, а повтор Shift тапом не является.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyPhase {
    Press,
    Repeat,
    Release,
}

#[derive(Debug)]
struct RuntimeState {
    token: String,
    token_layout: Layout,
    token_window: Option<ActiveWindowContext>,
    consumed_release_keys: Vec<Key>,
    modifiers: ModifierState,
    suppressor: InjectionSuppressor,
    /// Пассивный захват (passive/X11 RECORD): ввод не изымается, события
    /// доходят до системы сами. Системный аккорд Alt+Shift переключает
    /// раскладку сам — демону нельзя дублировать SwitchLayout.
    passive_capture: bool,
    /// Стейт-машина двойного Shift (T1.5, тайминги Caramba 100/300/750).
    double_shift: DoubleShiftDetector,
    /// Стейт-машина одиночного Shift (T3.3, Д4, окно features.
    /// singleshift_window_ms).
    single_shift: SingleShiftDetector,
    /// Флаг смены активного окна (T4.1): наблюдатель фокуса выставляет,
    /// бэкенд-цикл потребляет через `consume_focus_change`.
    focus_changed: Arc<AtomicBool>,
    recent_auto_correction: Option<RecentAutoCorrection>,
    /// K1: снапшот непрочитанных событий ввода, обновляемый бэкенд-циклом
    /// перед обработкой каждого события (остаток текущего батча + батчи,
    /// ещё не забранные из канала). Ненулевой в момент границы слова —
    /// пользователь продолжает набор, инъекция замены откладывается.
    pending_events: usize,
    /// K1: автозамена, отложенная с границы слова до ближайшей тишины
    /// (`execute_deferred_replacement`); отменяется любым новым вводом
    /// (handle_event) и сменой активного окна (consume_focus_change).
    pending_replacement: Option<DeferredReplacement>,
    /// T3 (a): TTL-кэш раскладки — значение и момент реального опроса.
    /// Горячий путь (буквы) читает раскладку из кэша не дольше
    /// [`LAYOUT_CACHE_TTL`] после реального опроса; гарантированный ре-опрос
    /// выполняется перед принятием решения о Replace (ветка границы) и
    /// после switch_to.
    layout_cache: Option<(Layout, Instant)>,
    /// K6 (a): общий с ридерами монотонный счётчик физических press-событий
    /// (клавиши, автоповторы, клики мыши). Ридеры инкрементируют его при
    /// каждом fetch; цикл замеряет до решения о замене и перед инъекцией —
    /// дельта выявляет ввод, пришедший в микро-окне между ними (K6 (b)),
    /// где снапшот K1 уже ничего не видит.
    physical_press_counter: Arc<AtomicU64>,
    /// K12 (a): момент завершения последнего mouse-drag'а/клика (MouseRelease).
    /// primary selection в системе хранится вечно, поэтому непустое выделение
    /// само по себе не означает жест «над выделением»: активность определяется
    /// свежестью drag'а ([`Self::selection_input_active`]).
    mouse_drag_end: Option<Instant>,
    /// K12 (a): момент последнего клавиатурного нажатия не-модификатора
    /// (нажатия и автоповторы; тапы Shift жестов не считаются — см.
    /// [`is_modifier_key`]). Клавиатурная активность после drag'а означает,
    /// что пользователь уже печатает, — выделение неактивно.
    last_keyboard_press: Option<Instant>,
    /// K10: источник чтения primary selection для жеста DoubleShift над
    /// выделением (`features.doubleshift_selection`). Производственное
    /// значение — [`selected_text::capture_selection_text`] (внешний
    /// подпроцесс xclip/xsel/wl-paste, таймаут 500 мс). Поле, а не прямой
    /// вызов — шов для тестов: на хосте с установленными утилитами
    /// реальное чтение сделало бы тесты жеста зависимыми от live-состояния
    /// рабочего стола (primary selection переживает жест).
    doubleshift_selection_reader: fn() -> ClipboardResult<Option<String>>,
    /// K12c: источник фактического CapsLock для инъекции замены
    /// ([`effective_injection_caps_lock`]). Производственное значение —
    /// [`myswitcher_platform::query_physical_caps_lock`] (EVIOCGLED
    /// физических клавиатур). Поле, а не прямой вызов — шов для тестов:
    /// unit-среда не может открыть /dev/input (по аналогии с
    /// `doubleshift_selection_reader`).
    caps_lock_probe: fn() -> Option<bool>,
}

impl RuntimeState {
    /// Тестовый конструктор: без связи с наблюдателем фокуса (T4.1) и со
    /// свежим счётчиком press'ов.
    #[cfg(test)]
    fn new(initial_layout: Layout) -> Self {
        let mut state = Self::with_focus_tracking(
            initial_layout,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        // K10: в тестах по умолчанию clipboard-бэкенд недоступен (как на
        // хосте без xclip/xsel/wl-paste) — жест-тесты не зависят от live
        // primary selection рабочего стола. Тесты пути выделения подменяют
        // поле детерминированной заглушкой явно.
        state.doubleshift_selection_reader =
            || Err(myswitcher_platform::ClipboardError::NotAvailable);
        // K12c: в тестах LED-факт по умолчанию недоступен (unit-среда без
        // /dev/input) — инъекции идут по tracked-модели; тесты факта
        // подменяют поле детерминированной заглушкой явно.
        state.caps_lock_probe = || None;
        state
    }

    /// T4.1: состояние, связанное с потоком-наблюдателем фокуса общим
    /// флагом (`spawn_focus_watcher`); K6 (a): счётчик press'ов — тот же
    /// Arc, что инкрементируют ридеры (`EventQueue.physical_press_counter`).
    fn with_focus_tracking(
        initial_layout: Layout,
        focus_changed: Arc<AtomicBool>,
        physical_press_counter: Arc<AtomicU64>,
    ) -> Self {
        Self {
            token: String::new(),
            token_layout: initial_layout,
            token_window: None,
            consumed_release_keys: Vec::new(),
            modifiers: ModifierState::default(),
            suppressor: InjectionSuppressor::new(),
            passive_capture: false,
            double_shift: DoubleShiftDetector::new(),
            single_shift: SingleShiftDetector::new(),
            focus_changed,
            recent_auto_correction: None,
            pending_events: 0,
            pending_replacement: None,
            layout_cache: None,
            physical_press_counter,
            mouse_drag_end: None,
            last_keyboard_press: None,
            doubleshift_selection_reader: selected_text::capture_selection_text,
            caps_lock_probe: myswitcher_platform::query_physical_caps_lock,
        }
    }

    fn clear_token(&mut self) {
        self.token.clear();
        self.token_window = None;
    }

    /// T3 (a): закэшированная раскладка, если кэш ещё свежий (TTL не истёк).
    fn fresh_cached_layout(&self) -> Option<Layout> {
        let (layout, at) = self.layout_cache.as_ref()?;
        (at.elapsed() < LAYOUT_CACHE_TTL).then(|| layout.clone())
    }

    /// T3 (a): заполнить кэш раскладки. После подтверждённого switch_to
    /// (switch_layout_verified) значение подтверждено реальными опросами
    /// poll_layout_until; в optimistic-путях (хоткей SwitchLayout,
    /// switch_to_en_on_focus) — как и active_layout, кэш оптимистичен:
    /// фактическое состояние подхватит TTL-обновление.
    fn refresh_layout_cache(&mut self, layout: Layout) {
        self.layout_cache = Some((layout, Instant::now()));
    }

    /// Тестовый хелпер (T3 (a)): состарить кэш раскладки до истечения TTL,
    /// не ожидая 200 мс реального времени в тесте.
    #[cfg(test)]
    fn expire_layout_cache(&mut self) {
        if let Some((_, at)) = self.layout_cache.as_mut() {
            *at = Instant::now() - LAYOUT_CACHE_TTL;
        }
    }

    /// K12 (a): фиксация завершения mouse-drag'а/клика (MouseRelease).
    /// Время передаётся снаружи (как в `track_single_shift`) — тесты
    /// подставляют Instant без реального ожидания.
    fn note_mouse_drag_end(&mut self, now: Instant) {
        self.mouse_drag_end = Some(now);
    }

    /// K12 (a): фиксация клавиатурной активности (не-модификаторное нажатие
    /// или автоповтор). Время передаётся снаружи — тесты подставляют Instant.
    fn note_keyboard_press(&mut self, now: Instant) {
        self.last_keyboard_press = Some(now);
    }

    /// K12 (a): активно ли выделение по свежести ввода (см.
    /// [`selection_input_active`]) — завершение drag'а самое свежее из
    /// трекинговых событий ввода и не старше [`SELECTION_FRESHNESS_WINDOW`].
    fn selection_input_active(&self, now: Instant) -> bool {
        selection_input_active(
            self.mouse_drag_end,
            self.last_keyboard_press,
            now,
            SELECTION_FRESHNESS_WINDOW,
        )
    }

    /// T5.1: изъять набранный токен на границе слова вместо `clone()` —
    /// конвертация работает со строкой без лишней аллокации. Выделенный
    /// буфер возвращается в состояние через [`Self::restore_token_buffer`],
    /// поэтому ёмкость переиспользуется следующим словом.
    fn take_token(&mut self) -> String {
        std::mem::take(&mut self.token)
    }

    /// T5.1: вернуть буфер изъятого токена и сбросить контекст слова
    /// (эквивалент `clear_token`, но с сохранением ёмкости буфера).
    fn restore_token_buffer(&mut self, token: String) {
        self.token = token;
        self.clear_token();
    }

    /// T4.1: пометка от потока-наблюдателя фокуса — активное окно сменилось.
    /// Продовые пути пишут в `Arc<AtomicBool>` напрямую из наблюдателя; метод
    /// нужен тестам обработчика события.
    #[cfg(test)]
    fn mark_focus_changed(&self) {
        self.focus_changed.store(true, Ordering::Relaxed);
    }

    /// T4.1: потребляет пометку смены активного окна.
    fn take_focus_changed(&self) -> bool {
        self.focus_changed.swap(false, Ordering::Relaxed)
    }

    fn pop_token_char(&mut self) {
        self.token.pop();
    }

    fn capture_window_context(&mut self) {
        self.token_window = capture_active_window_context();
    }

    fn hotkey_modifiers(&self) -> crate::hotkeys::HotkeyModifiers {
        crate::hotkeys::HotkeyModifiers {
            ctrl: self.modifiers.ctrl,
            shift: self.modifiers.shift,
            alt: self.modifiers.alt,
            meta: self.modifiers.meta,
        }
    }

    fn mark_consumed_releases<I>(&mut self, keys: I)
    where
        I: IntoIterator<Item = Key>,
    {
        for key in keys {
            if !self.consumed_release_keys.contains(&key) {
                self.consumed_release_keys.push(key);
            }
        }
    }

    fn consume_suppressed_release(&mut self, key: Key, value: i32) -> bool {
        if value != 0 {
            return false;
        }

        if let Some(index) = self
            .consumed_release_keys
            .iter()
            .position(|item| *item == key)
        {
            self.consumed_release_keys.remove(index);
            return true;
        }

        false
    }

    fn decision_context(&self, active_layout: Layout, manual: bool) -> DecisionContext {
        DecisionContext {
            active_layout,
            previous_token: None,
            app_name: self
                .token_window
                .as_ref()
                .and_then(|item| item.app_name.clone()),
            window_class: self
                .token_window
                .as_ref()
                .and_then(|item| item.window_class.clone()),
            field_kind: self
                .token_window
                .as_ref()
                .map(|item| item.field_kind)
                .unwrap_or(FieldKind::Normal),
            manual,
            // K7: базовый контекст флаг не ставит; ручной путь последнего
            // слова (trigger_last_word_conversion) форсирует его сам.
            force_relayout: false,
        }
    }

    /// T5.1: вариант [`Self::decision_context`] для границы слова — строки
    /// контекста окна забираются без клонирования, потому что `token_window`
    /// всё равно сбрасывается в конце ветки (`clear_token`). Вызывать, когда
    /// тайминги профиля окна уже сняты.
    fn decision_context_take(&mut self, active_layout: Layout, manual: bool) -> DecisionContext {
        let (app_name, window_class, field_kind) = match self.token_window.take() {
            Some(window) => (window.app_name, window.window_class, window.field_kind),
            None => (None, None, FieldKind::Normal),
        };
        DecisionContext {
            active_layout,
            previous_token: None,
            app_name,
            window_class,
            field_kind,
            manual,
            // K7: граница слова — авто-путь, force_relayout не ставится.
            force_relayout: false,
        }
    }

    fn remember_auto_correction(&mut self, typed_token: String, decision: Decision) {
        self.recent_auto_correction = Some(RecentAutoCorrection {
            typed_token,
            decision,
            at: Instant::now(),
        });
    }

    fn take_recent_false_positive(&mut self) -> Option<RecentAutoCorrection> {
        let correction = self.recent_auto_correction.take()?;
        if correction.at.elapsed() <= Duration::from_secs(2) {
            Some(correction)
        } else {
            None
        }
    }

    /// Любая другая клавиша (или клик мыши, или сработавший хоткей)
    /// отменяет оба жеста на Shift: незавершённый DoubleShift (T1.5) и
    /// одиночный тап (T3.3).
    fn cancel_shift_gestures(&mut self) {
        self.double_shift.on_other_key_press();
        self.single_shift.on_other_key_press();
    }

    /// Ждёт ли одиночный тап (T3.3) истечения окна.
    fn single_shift_awaiting_expiry(&self) -> bool {
        self.single_shift.is_awaiting_expiry()
    }

    /// Отменяет ждущий истечения окна одиночный тап (T3.3): второй тап
    /// пришёл в окно — жест распознаётся двойным (T1.5), либо флаг фичи
    /// выключен между тапом и истечением окна.
    fn cancel_single_shift(&mut self) {
        self.single_shift.on_other_key_press();
    }

    /// Событие Shift для стейт-машины одиночного тапа (T3.3): нажатие,
    /// автоповтор или отпускание. Время передаётся снаружи; удержание
    /// дольше `hold_cancel` — модификатор, а не тап (тайминг DoubleShift).
    fn track_single_shift(&mut self, phase: KeyPhase, now: Instant, hold_cancel: Duration) {
        match phase {
            KeyPhase::Press => self.single_shift.on_shift_press(now),
            // Автоповтор: Shift всё ещё удерживается — тап не завершён.
            KeyPhase::Repeat => {}
            KeyPhase::Release => self.single_shift.on_shift_release(now, hold_cancel),
        }
    }

    /// Окно одиночного тапа истекло без второго тапа (T3.3): жест
    /// распознан и потреблён.
    fn take_single_shift_expired(&mut self, now: Instant, window: Duration) -> bool {
        self.single_shift.take_expired(now, window)
    }

    /// Стейт-машина DoubleShift (T1.5, паритет Caramba): возвращает `true`
    /// на нажатии второго тапа, если пауза между тапами попала в окно
    /// `[min_gap, window]`, между тапами не было других клавиш, а удержание
    /// Shift не превысило `hold_cancel`. Автоповторы и отпускания жест не
    /// завершают (отпускание лишь завершает/отменяет первый тап).
    fn check_double_shift(
        &mut self,
        phase: KeyPhase,
        now: Instant,
        timings: &SplitShiftTimings,
    ) -> bool {
        match phase {
            KeyPhase::Press => self.double_shift.on_shift_press(now, timings),
            // Автоповтор: Shift всё ещё удерживается — решение о тапе
            // принимается по фактическому отпусканию.
            KeyPhase::Repeat => false,
            KeyPhase::Release => {
                self.double_shift.on_shift_release(now, timings);
                false
            }
        }
    }
}

#[derive(Debug, Clone)]
struct RecentAutoCorrection {
    typed_token: String,
    decision: Decision,
    at: Instant,
}

#[derive(Debug, Default)]
struct ModifierState {
    shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
    caps_lock: bool,
}

impl ModifierState {
    fn update(&mut self, key: Key, value: i32) {
        let pressed = value != 0;

        match key {
            Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT => self.shift = pressed,
            Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => self.ctrl = pressed,
            Key::KEY_LEFTALT | Key::KEY_RIGHTALT => self.alt = pressed,
            Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => self.meta = pressed,
            Key::KEY_CAPSLOCK if value == 1 => self.caps_lock = !self.caps_lock,
            _ => {}
        }
    }

    fn has_blocking_modifier(&self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

#[cfg(test)]
mod tests {
    use super::boundary_supports_replace;
    use super::doubleshift_uses_selection_path;
    use super::effective_injection_caps_lock;
    use super::evdev_degraded_mode;
    use super::is_modifier_key;
    use super::replace_last_token;
    use super::replace_selected_text;
    use super::selection_input_active;
    use super::split_trailing_hyphen;
    use super::{
        consume_focus_change, handle_event, poll_single_shift_expiry, sync_layout,
        verify_poll_delay, EventQueue, InjectionSuppressed, KeyPhase, LayoutPollMode,
        RacePolicy, RecoveryBackoff, ReplaceParams, ReplacementRaced, RuntimeState,
        SELECTION_FRESHNESS_WINDOW, SwitchTimings,
    };
    use crate::app::DaemonApp;
    use crate::hotkeys::SplitShiftTimings;
    use crate::stats::DaemonStats;
    use anyhow::Result;
    use evdev::Key;
    use myswitcher_config::{
        AppConfig, AppPaths, AppProfile, BackendConfig, BackendMode, HotkeyTimings,
    };
    use myswitcher_core::Layout;
    use myswitcher_platform::{
        key_to_char, ClipboardError, ClipboardResult, InjectionSuppressor, Injector,
        KeyStroke, LayoutController, MouseButton, PlatformInputEvent, SessionType,
    };
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn evdev_fallback_prefers_wayland_in_wayland_session() {
        let config = BackendConfig::default();
        assert_eq!(
            evdev_degraded_mode(&config, SessionType::Wayland),
            Some(BackendMode::Wayland)
        );
    }

    #[test]
    fn evdev_fallback_prefers_x11_in_x11_session() {
        let config = BackendConfig::default();
        assert_eq!(
            evdev_degraded_mode(&config, SessionType::X11),
            Some(BackendMode::X11)
        );
    }

    #[test]
    fn evdev_fallback_is_disabled_if_backend_is_turned_off() {
        let config = BackendConfig {
            enable_wayland: false,
            ..BackendConfig::default()
        };
        assert_eq!(evdev_degraded_mode(&config, SessionType::Wayland), None);
    }

    /// Общий журнал операций инжектора и контроллера раскладки для проверки порядка.
    #[derive(Clone, Default)]
    struct EventLog {
        events: std::sync::Arc<parking_lot::Mutex<Vec<RecordedEvent>>>,
    }

    impl EventLog {
        fn push(&self, event: RecordedEvent) {
            self.events.lock().push(event);
        }

        fn snapshot(&self) -> Vec<RecordedEvent> {
            self.events.lock().clone()
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum RecordedEvent {
        SwitchTo(Layout),
        EmitChar(Layout, char, bool),
        EmitKeyPress(u16),
        EmitKeyRelease(u16),
        /// K6 (c): одна пачка emit_key_clicks (клавиша, число кликов) —
        /// пишут моки, переопределяющие батч-метод трейта.
        EmitKeyClickBatch(u16, usize),
        /// K11: одна пачка emit_keystrokes — кейстроки перенабора с
        /// shift-флагами в точном порядке (пишут моки, переопределяющие
        /// батч-метод; переносит весь retype одним вызовом).
        EmitKeystrokes(Vec<KeyStroke>),
        /// K12a: stage paste-пути — буфер обмена прочитан (сохранение
        /// старого текста) и replacement записан.
        StageClipboard(String),
        /// K12a: восстановление старого CLIPBOARD после paste-пути.
        RestoreClipboard(Option<String>),
    }

    /// Мок-инжектор: ничего не вводит, только записывает вызовы.
    struct RecordingInjector {
        log: EventLog,
    }

    impl Injector for RecordingInjector {
        fn emit_key_press(&mut self, key: Key) -> Result<()> {
            self.log.push(RecordedEvent::EmitKeyPress(key.code()));
            Ok(())
        }

        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.log.push(RecordedEvent::EmitKeyRelease(key.code()));
            Ok(())
        }

        fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
            self.log
                .push(RecordedEvent::EmitChar(layout, ch, caps_lock));
            Ok(())
        }

        fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
            self.log
                .push(RecordedEvent::EmitKeystrokes(keys.to_vec()));
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "recording"
        }
    }

    /// Мок-контроллер раскладки: записывает переключения и реально меняет
    /// текущую раскладку (verify-поллинг видит применённый свитч).
    struct RecordingLayoutController {
        log: EventLog,
        current: Layout,
    }

    impl RecordingLayoutController {
        fn new(log: EventLog) -> Self {
            Self {
                log,
                current: Layout::EnUs,
            }
        }
    }

    impl LayoutController for RecordingLayoutController {
        fn backend_name(&self) -> &'static str {
            "recording"
        }

        fn current_layout(&self) -> Result<Layout> {
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.log.push(RecordedEvent::SwitchTo(layout.clone()));
            self.current = layout;
            Ok(())
        }
    }

    /// Мок-контроллер, у которого первые `stuck_switches` переключений
    /// «выполняются успешно», но раскладку не меняют (композитор не применил
    /// свитч) — сценарий verify-поллинга T1.4.
    struct FlakyLayoutController {
        log: EventLog,
        stuck_switches: usize,
        current: Layout,
    }

    impl LayoutController for FlakyLayoutController {
        fn backend_name(&self) -> &'static str {
            "flaky"
        }

        fn current_layout(&self) -> Result<Layout> {
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.log.push(RecordedEvent::SwitchTo(layout.clone()));
            if self.stuck_switches > 0 {
                self.stuck_switches -= 1;
                return Ok(());
            }
            self.current = layout;
            Ok(())
        }
    }

    /// Мок-контроллер со счётчиком внешних опросов current_layout: проверка
    /// TTL-кэша раскладки (T3 (a)) — горячий путь не должен дёргать контроллер
    /// на каждое нажатие.
    struct PollCountingController {
        current: Layout,
        polls: std::cell::Cell<usize>,
    }

    impl LayoutController for PollCountingController {
        fn backend_name(&self) -> &'static str {
            "poll-counting"
        }

        fn current_layout(&self) -> Result<Layout> {
            self.polls.set(self.polls.get() + 1);
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.current = layout;
            Ok(())
        }
    }

    /// Быстрые тайминги для тестов: verify подтверждается моком мгновенно,
    /// задержки минимальны, но число ретраев — дефолтное.
    fn test_timings() -> SwitchTimings {
        SwitchTimings {
            layout_activation_to_backspaces: Duration::from_millis(1),
            backspaces_to_retyping: Duration::from_millis(1),
            per_char_delay: Duration::from_millis(1),
            verify_timeout: Duration::from_millis(50),
            num_retries: 3,
            retry_delay: Duration::from_millis(1),
        }
    }

    /// Прогоняет replace_last_token через мок-инжектор и возвращает журнал.
    fn run_replace_last_token(
        original_token: &str,
        boundary: Option<char>,
        replacement: &str,
    ) -> Vec<RecordedEvent> {
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));
        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token,
            boundary,
            replacement,
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision: counter.load(Ordering::Acquire),
            race_policy: RacePolicy::Defer,
        })
        .expect("replace_last_token should succeed for emittable text");
        log.snapshot()
    }

    /// Количество кликов backspace (нажатий KEY_BACKSPACE) в журнале.
    /// Пачки (K6 (c)) вносят в счёт своё число кликов.
    fn count_backspace_clicks(events: &[RecordedEvent]) -> usize {
        events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_BACKSPACE.code() => Some(1),
                RecordedEvent::EmitKeyClickBatch(code, count)
                    if *code == Key::KEY_BACKSPACE.code() =>
                {
                    Some(*count)
                }
                _ => None,
            })
            .sum()
    }

    /// Символы, введённые в replace-путях, в порядке инъекции: прежний
    /// emit_char-путь (replace_selected_text до T6) и новый батч
    /// emit_keystrokes (replace_last_token с K11). Кейстроки батча
    /// резолвятся обратно в символы keymap'ом; RU-раскладка и caps=false —
    /// контекст всех replace_last_token-тестов (caps-факт см.
    /// [`emitted_chars_with_caps`]).
    fn emitted_chars(events: &[RecordedEvent]) -> Vec<char> {
        emitted_chars_with_caps(events, false)
    }

    /// То же с явным caps-фактом инъекции: эффективный shift кейстрока —
    /// recorded_shift ^ caps, как в KeyMapEntry::output.
    fn emitted_chars_with_caps(events: &[RecordedEvent], caps: bool) -> Vec<char> {
        let mut chars = Vec::new();
        for event in events {
            match event {
                RecordedEvent::EmitChar(_, ch, _) => chars.push(*ch),
                RecordedEvent::EmitKeystrokes(strokes) => {
                    for stroke in strokes {
                        if let Some(ch) = key_to_char(Layout::Ru, stroke.key, stroke.shift, caps) {
                            chars.push(ch);
                        }
                    }
                }
                _ => {}
            }
        }
        chars
    }

    /// Фаза стирания: события между переключением раскладки и первым
    /// введённым символом/батчем перенабора (порядок T1.4/K6/K11:
    /// switch(+verify) → backspaces → перенабор).
    fn erasure_phase(events: &[RecordedEvent]) -> &[RecordedEvent] {
        let switch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .expect("replacement must switch layout before erasing");
        let first_retype_pos = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitChar(..) | RecordedEvent::EmitKeystrokes(..)
                )
            })
            .unwrap_or(events.len());
        &events[switch_pos + 1..first_retype_pos]
    }

    /// K12a: заглушка PasteClipboard для тестов replace_selected_text:
    /// пишет stage/restore в общий EventLog (порядок с инъекцией
    /// проверяется одним журналом) и возвращает заданный исход stage.
    struct FakePasteClipboard {
        log: EventLog,
        /// Исход stage: Ok(saved) — буфер доступен (paste-путь);
        /// Err — недоступен (fallback на посимвольную инжекцию).
        stage: ClipboardResult<Option<String>>,
    }

    impl FakePasteClipboard {
        /// Буфер доступен, «старый» текст — `old`.
        fn available(log: EventLog, old: &str) -> Self {
            Self {
                log,
                stage: Ok(Some(old.to_string())),
            }
        }

        /// Буфер недоступен — paste-путь не начинается.
        fn unavailable(log: EventLog) -> Self {
            Self {
                log,
                stage: Err(ClipboardError::NotAvailable),
            }
        }
    }

    impl crate::selected_text::PasteClipboard for FakePasteClipboard {
        fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
            self.log
                .push(RecordedEvent::StageClipboard(replacement.to_string()));
            self.stage.clone()
        }

        fn restore(&self, saved: Option<String>) {
            self.log.push(RecordedEvent::RestoreClipboard(saved));
        }
    }

    #[test]
    fn replace_selected_text_paste_path_stages_then_switches_then_ctrl_v() {
        // K12a, критерий приёмки: порядок событий paste-пути —
        // set_clipboard (stage) → switch_layout_verified → батч Ctrl+V,
        // затем асинхронное восстановление старого буфера.
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");

        replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &clipboard,
        )
        .expect("paste path should succeed on the fake clipboard");

        assert_eq!(
            log.snapshot(),
            vec![
                RecordedEvent::StageClipboard("замена".to_string()),
                RecordedEvent::SwitchTo(Layout::Ru),
                // Батч Ctrl+V дефолтной реализации (RecordingInjector не
                // переопределяет emit_ctrl_v): CTRL down → V press →
                // V release → CTRL up — удержание CTRL между press и release V.
                RecordedEvent::EmitKeyPress(Key::KEY_LEFTCTRL.code()),
                RecordedEvent::EmitKeyPress(Key::KEY_V.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_V.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_LEFTCTRL.code()),
                RecordedEvent::RestoreClipboard(Some("старый текст".to_string())),
            ],
            "exact K12a order: stage clipboard, switch layout, Ctrl+V batch, restore"
        );
    }

    #[test]
    fn replace_selected_text_paste_path_carries_unsupported_characters() {
        // K12a: paste-путь не набирает символы кейстроками — текст любого
        // содержания (например 'π', отсутствующий в KEYMAP) уходит буфером.
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard {
            log: log.clone(),
            stage: Ok(None), // буфер был пуст — восстанавливать нечего
        };

        replace_selected_text(
            &mut injector,
            &mut controller,
            "пπт",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &clipboard,
        )
        .expect("paste path carries any unicode without per-char emission");

        let events = log.snapshot();
        assert_eq!(
            events[0],
            RecordedEvent::StageClipboard("пπт".to_string())
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_V.code())),
            "Ctrl+V batch must be injected"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::EmitChar(..))),
            "paste path must not emit characters"
        );
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(None)),
            "empty saved clipboard restores nothing"
        );
    }

    #[test]
    fn replace_selected_text_paste_path_restores_clipboard_when_suppressed() {
        // K12a: вставка подавлена suppress-окном — замена не выполнена, но
        // буфер обязан вернуться к старому тексту (restore в любом исходе).
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        // Заранее открываем suppress-окно: следующий safe_inject_text подавлен.
        myswitcher_platform::injection::should_inject(&suppressor);
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &clipboard,
        );

        let error = result.expect_err("suppressed injection must be InjectionSuppressed");
        assert!(
            error.is::<InjectionSuppressed>(),
            "must be InjectionSuppressed, got: {error}"
        );
        let events = log.snapshot();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(..))),
            "suppressed paste must not switch the layout"
        );
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(Some(
                "старый текст".to_string()
            ))),
            "old clipboard must be restored even when the paste was suppressed"
        );
    }

    #[test]
    fn replace_selected_text_per_char_fallback_emits_each_char_once_after_layout_switch() {
        // K12a fallback: clipboard недоступен (stage вернул Err) — прежний
        // посимвольный путь «печати поверх выделения».
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::unavailable(log.clone());

        replace_selected_text(
            &mut injector,
            &mut controller,
            "привет",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &clipboard,
        )
        .expect("injection of emittable text should succeed");

        let events = log.snapshot();
        // Единственная clipboard-операция — неудачная попытка stage (заглушка
        // пишет её до возврата Err); restore нет.
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, RecordedEvent::StageClipboard(..)))
                .count(),
            1,
            "exactly one failed stage attempt"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::RestoreClipboard(..))),
            "failed stage must not schedule a restore"
        );
        // Инъекция: переключение раскладки до любого символа, затем каждый
        // символ ровно один раз, в исходном порядке и целевой раскладкой.
        let injection_events: Vec<RecordedEvent> = events
            .iter()
            .filter(|event| {
                !matches!(
                    event,
                    RecordedEvent::StageClipboard(..) | RecordedEvent::RestoreClipboard(..)
                )
            })
            .cloned()
            .collect();
        assert_eq!(
            injection_events[0],
            RecordedEvent::SwitchTo(Layout::Ru)
        );
        let expected: Vec<RecordedEvent> = "привет"
            .chars()
            .map(|ch| RecordedEvent::EmitChar(Layout::Ru, ch, false))
            .collect();
        assert_eq!(injection_events[1..], expected);
    }

    #[test]
    fn replace_selected_text_per_char_fallback_bails_before_injection_on_unsupported_char() {
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::unavailable(log.clone());

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "пπт", // 'π' отсутствует в KEYMAP
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &clipboard,
        );

        // Ошибка — и ни одна часть текста не введена: в журнале только
        // неудачная попытка stage (заглушка пишет её до возврата Err), ни
        // переключения раскладки, ни символов.
        assert!(result.is_err());
        let events = log.snapshot();
        assert!(
            events
                .iter()
                .all(|event| matches!(event, RecordedEvent::StageClipboard(..))),
            "fallback must bail before any injection: {events:?}"
        );
    }

    fn test_daemon_paths(root: &std::path::Path) -> AppPaths {
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let log_dir = root.join("logs");
        AppPaths {
            portable_mode: false,
            portable_root: None,
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
            ml_model_path: data_dir.join("tiny_model.json"),
            ml_feedback_path: data_dir.join("ml_feedback.json"),
            crash_state_path: state_dir.join("crash_state.json"),
            config_dir,
            data_dir,
            state_dir,
            log_dir,
        }
    }

    #[test]
    fn handle_event_counts_presses_as_keystrokes() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let paths = test_daemon_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let app: Arc<Mutex<DaemonApp>> = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        // Press 'a' and one auto-repeat: both are press-phase keystrokes.
        for event in [
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
            PlatformInputEvent::KeyRepeat { key: Key::KEY_A },
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                event,
            )
            .expect("handle_event failed");
        }
        assert_eq!(app.lock().stats.total_keystrokes, 2);

        // Releases are not keystrokes.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease { key: Key::KEY_A },
        )
        .expect("handle_event failed");
        assert_eq!(app.lock().stats.total_keystrokes, 2);
    }

    #[test]
    fn mouse_click_resets_unfinished_token() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let paths = test_daemon_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let app: Arc<Mutex<DaemonApp>> = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            // Type an unfinished word.
            let keystrokes_before = app.lock().stats.total_keystrokes;
            for key in [Key::KEY_P, Key::KEY_R] {
                handle_event(
                    app.clone(),
                    &mut controller,
                    &mut injector,
                    &mut state,
                    PlatformInputEvent::KeyPress { key },
                )
                .expect("handle_event failed");
            }
            assert_eq!(state.token, "pr");
            assert_eq!(app.lock().stats.total_keystrokes, keystrokes_before + 2);

            // A click is a word boundary: the token and its context are fully
            // reset, and the mouse is never replayed.
            let should_forward = handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::MousePress { button },
            )
            .expect("handle_event failed");

            assert!(state.token.is_empty());
            assert!(state.token_window.is_none());
            assert!(!should_forward);
            assert!(injector.log.snapshot().is_empty());
            // A click is not a keystroke.
            assert_eq!(app.lock().stats.total_keystrokes, keystrokes_before + 2);
        }
    }

    #[test]
    fn mouse_release_does_not_touch_token_and_is_not_forwarded() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let paths = test_daemon_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let app: Arc<Mutex<DaemonApp>> = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_P },
        )
        .expect("handle_event failed");
        assert_eq!(state.token, "p");

        // Only the press (click) is a boundary; the release is a no-op.
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        )
        .expect("handle_event failed");

        assert_eq!(state.token, "p");
        assert!(!should_forward);
        assert!(injector.log.snapshot().is_empty());
    }

    #[test]
    fn recovery_backoff_doubles_and_caps_delay() {
        let mut backoff = RecoveryBackoff::new();
        let mut now = std::time::Instant::now();
        let mut expected = RecoveryBackoff::BASE_DELAY;

        for _ in 0..10 {
            assert!(backoff.ready(now));
            let delay = backoff.schedule_next(now);
            assert_eq!(delay, expected);
            assert!(!backoff.ready(now + delay - Duration::from_millis(1)));
            // Advance to the moment the next attempt is due.
            now += delay;
            assert!(backoff.ready(now));
            expected = (expected * 2).min(RecoveryBackoff::MAX_DELAY);
        }
    }

    #[test]
    fn recovery_backoff_reset_restarts_from_base_delay() {
        let mut backoff = RecoveryBackoff::new();
        let now = std::time::Instant::now();

        backoff.schedule_next(now);
        backoff.schedule_next(now);
        assert_eq!(backoff.schedule_next(now), Duration::from_secs(4));

        backoff.reset();
        assert_eq!(backoff.schedule_next(now), Duration::from_secs(1));
    }

    fn replace_daemon_app(config: AppConfig, root: &std::path::Path) -> Arc<Mutex<DaemonApp>> {
        let paths = test_daemon_paths(root);
        paths.ensure().expect("failed to create test dirs");
        Arc::new(Mutex::new(
            DaemonApp::from_config(
                config,
                paths.config_path.clone(),
                paths,
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ))
    }

    /// Набирает 'ghbdtn' посимвольно и завершает нажатием Enter.
    fn type_ghbdtn_and_enter(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                controller,
                injector,
                state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_ENTER,
            },
        )
        .expect("handle_event failed");
    }

    #[test]
    fn enter_boundary_triggers_auto_replace_and_reinjects_newline_last() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        // Общий журнал инжектора и контроллера — проверяем порядок операций.
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert!(
            !events.is_empty(),
            "Enter must trigger replacement injection"
        );

        // Порядок T1.4: первым действием подтверждается переключение
        // раскладки, затем стирание: слово + сам символ '\n' (backspace на 1
        // больше).
        assert_eq!(events[0], RecordedEvent::SwitchTo(Layout::Ru));
        let erasure = erasure_phase(&events);
        let backspace_clicks = erasure
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_BACKSPACE.code()
                )
            })
            .count();
        assert_eq!(
            backspace_clicks, 7,
            "6 chars of 'ghbdtn' plus the Enter char itself"
        );
        assert!(
            erasure.iter().all(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(_) | RecordedEvent::EmitKeyRelease(_)
            )),
            "erasure phase must contain only backspace clicks"
        );

        // Затем инъекция: сначала слово, '\n' — последним символом. С K11
        // перенабор уходит одной пачкой emit_keystrokes; кейстроки собраны
        // с целевой раскладкой (SwitchTo(Ru) выше, verify подтверждает) и
        // резолвятся в RU-keymap ровно в текст замены.
        assert_eq!(
            emitted_chars(&events),
            "привет\n".chars().collect::<Vec<char>>()
        );

        assert!(state.token.is_empty());
    }

    #[test]
    fn ambiguous_punctuation_keys_keep_token_whole_across_boundary() {
        // Критерий приёмки K2 (аудит C5/C23/C33): «абажур», набранное в
        // EN-раскладке, — это клавиши f , f ; e h. KEY_COMMA и KEY_SEMICOLON
        // дают ',' и ';' — is_boundary считал их границей и резал токен
        // («f»/«f»/«eh»), хотя те же физические клавиши в RU дают буквы
        // «б» и «ж». Теперь токен не режется: символы дописываются как есть
        // (латиницей), и на настоящей границе (Enter) слово доходит до
        // конвертации целиком.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_F,
            Key::KEY_COMMA,
            Key::KEY_F,
            Key::KEY_SEMICOLON,
            Key::KEY_E,
            Key::KEY_H,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        // Токен не разрезан по ',' и ';': слово собралось целиком.
        assert_eq!(state.token, "f,f;eh");
        assert!(
            log.snapshot().is_empty(),
            "no boundary (and no replacement) may happen mid-word"
        );

        // Enter — настоящая граница: слово целиком уходит в process_token,
        // буфер токена после границы пуст.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_ENTER,
            },
        )
        .expect("handle_event failed");

        assert!(
            state.token.is_empty(),
            "the boundary must consume the token"
        );
    }

    #[test]
    fn ambiguous_punctuation_word_converts_by_one_replacement_on_enter() {
        // Критерий приёмки K2 (аудит C33): «абажур», набранное в EN — клавиши
        // f , f ; e h. Раньше is_boundary резал токен по ',' и ';' и слово
        // целиком никогда не доходило до конвертации. Теперь граница
        // определяется по клавише, токен «f,f;eh» доезжает до Enter целиком
        // и конвертируется РОВНО ОДНОЙ заменой в «абажур» (пара парного
        // словаря; гард движка по цельным словам многосегментные осколки не
        // блокирует — см. pair_guard_spares_whole_words_but_reaches_
        // multi_segment_shards в myswitcher-core).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_F,
            Key::KEY_COMMA,
            Key::KEY_F,
            Key::KEY_SEMICOLON,
            Key::KEY_E,
            Key::KEY_H,
            Key::KEY_ENTER,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        let events = log.snapshot();
        assert_eq!(
            count_layout_switches(&events),
            1,
            "the whole token must be converted by exactly one replacement"
        );
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "target layout must be opposite of the token layout"
        );
        // 6 символов «f,f;eh» плюс сам Enter.
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(
            emitted_chars(&events),
            "абажур\n".chars().collect::<Vec<char>>()
        );
        assert!(state.token.is_empty());
    }

    #[test]
    fn real_boundaries_outside_layout_letter_keys_still_split_token() {
        // K2 не размывает прежние границы: сдвинутый ':' (та же клавиша, что
        // даёт «ж»), '.' с KEY_SLASH в RU-токене (в EN эта клавиша даёт '/',
        // не букву) и пробел режут токен как раньше.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        // EN-токен + сдвинутый ':': двоеточие — не буква ни в одной раскладке.
        for key in [Key::KEY_P, Key::KEY_R] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "pr");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SEMICOLON,
            },
        )
        .expect("':' press must be handled");
        assert!(
            state.token.is_empty(),
            "shifted ':' must still split the token"
        );
        assert!(
            log.snapshot().is_empty(),
            "'pr' is below min_auto_len: the boundary must not inject anything"
        );
        for event in [
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_SEMICOLON,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                event,
            )
            .expect("release must be handled");
        }

        // RU-токен + '.' с KEY_SLASH: в EN эта клавиша даёт '/', не букву —
        // двузначность «б»/«ю»/«ж» на неё не распространяется. Внешний свитч
        // при истёкшем TTL кэша (T3 (a)): буквенный путь узнаёт о фактической
        // раскладке через ре-опрос.
        controller.current = Layout::Ru;
        state.expire_layout_cache();
        for key in [Key::KEY_A, Key::KEY_D] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "фв");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SLASH,
            },
        )
        .expect("'.' press must be handled");
        assert!(
            state.token.is_empty(),
            "'.' from KEY_SLASH must still split the token"
        );
        assert!(log.snapshot().is_empty());

        // Пробел — граница как раньше. Внешний свитч назад в EN — тоже при
        // истёкшем TTL кэша (T3 (a)).
        controller.current = Layout::EnUs;
        state.expire_layout_cache();
        for key in [Key::KEY_P, Key::KEY_R] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "pr");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("space press must be handled");
        assert!(state.token.is_empty(), "space must still split the token");
        assert!(log.snapshot().is_empty());
    }

    #[test]
    fn enabled_switch_sound_spawns_player_on_auto_replace() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.sounds.enabled = true;
        let app = replace_daemon_app(config, temp.path());

        // Тестовый хук T2.6: вместо реального плеера спавнится "true".
        crate::sounds::override_spawn_for_tests(std::process::Command::new("true"));

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        // Замена произошла (ветка автозамены реально отработала) и звук
        // заспавнен ровно один раз — на одну автозамену один плеер.
        assert!(
            !injector.log.snapshot().is_empty(),
            "Enter must trigger replacement injection"
        );
        assert_eq!(
            app.lock().sounds_spawned,
            1,
            "enabled sound must spawn the player exactly once per auto replace"
        );
    }

    #[test]
    fn disabled_switch_sound_does_not_spawn_player() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        // sounds.enabled = false — дефолт AppConfig.
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        // Замена происходит, spawn плеера — нет.
        assert!(
            !injector.log.snapshot().is_empty(),
            "Enter must trigger replacement injection"
        );
        assert_eq!(
            app.lock().sounds_spawned,
            0,
            "disabled sound must not spawn the player"
        );
    }

    #[test]
    fn replace_on_enter_disabled_keeps_enter_as_plain_boundary() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.engine.replace_on_enter = false;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        // engine.replace_on_enter=false: решение Replace игнорируется для '\n',
        // инъекции нет, токен просто сбрасывается.
        assert!(log.snapshot().is_empty());
        assert!(state.token.is_empty());
    }

    #[test]
    fn boundary_supports_replace_gates_newline_only_by_flag() {
        assert!(boundary_supports_replace('\n', true));
        assert!(!boundary_supports_replace('\n', false));
        // '\t' никогда не поддерживает замену.
        assert!(!boundary_supports_replace('\t', true));
        assert!(!boundary_supports_replace('\t', false));
        // Остальные границы поддерживают замену независимо от флага.
        assert!(boundary_supports_replace(' ', true));
        assert!(boundary_supports_replace(' ', false));
    }

    // --- T1.6 (a): чёрный список клавиш Caramba -----------------------------

    #[test]
    fn caramba_blacklist_keys_reset_the_token() {
        // Критерий приёмки T1.6 (a): ровно набор Caramba (FUN_140313fd0 —
        // 15 VK) сбрасывает токен. KEY_ESC вне набора Caramba, но сохранён
        // явно (решение T1.6): ESC тоже завершает слово.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        for key in [
            Key::KEY_PAGEUP,
            Key::KEY_PAGEDOWN,
            Key::KEY_HOME,
            Key::KEY_END,
            Key::KEY_LEFT,
            Key::KEY_UP,
            Key::KEY_RIGHT,
            Key::KEY_DOWN,
            Key::KEY_INSERT,
            Key::KEY_DELETE,
            Key::KEY_PRINT,
            Key::KEY_LEFTMETA,
            Key::KEY_RIGHTMETA,
            Key::KEY_NUMLOCK,
            Key::KEY_SCROLLLOCK,
            Key::KEY_ESC,
        ] {
            // Свежий стейт на каждую клавишу: модификаторы (Win) не «залипают»
            // между итерациями и не искажают последующие проверки.
            let mut state = RuntimeState::new(Layout::EnUs);
            let mut injector = RecordingInjector {
                log: EventLog::default(),
            };
            let mut controller = RecordingLayoutController::new(EventLog::default());

            for letter in [Key::KEY_P, Key::KEY_R] {
                handle_event(
                    app.clone(),
                    &mut controller,
                    &mut injector,
                    &mut state,
                    PlatformInputEvent::KeyPress { key: letter },
                )
                .expect("handle_event failed");
            }
            assert_eq!(state.token, "pr", "setup before {key:?}");

            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");

            assert!(state.token.is_empty(), "{key:?} must reset the token");
        }
    }

    #[test]
    fn non_blacklisted_key_keeps_the_token() {
        // Контроль к (a): обычная буква не входит в чёрный список и не
        // сбрасывает токен — он растёт.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        for key in [Key::KEY_P, Key::KEY_R, Key::KEY_X] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "prx");
    }

    // --- T1.6 (b): срез завершающего '-' при финализации --------------------

    #[test]
    fn split_trailing_hyphen_slices_exactly_one_dash() {
        assert_eq!(split_trailing_hyphen("ghbdtn-"), ("ghbdtn", "-"));
        assert_eq!(split_trailing_hyphen("ghbdtn"), ("ghbdtn", ""));
        assert_eq!(split_trailing_hyphen("-"), ("", "-"));
        assert_eq!(split_trailing_hyphen(""), ("", ""));
        // Срезается ровно один дефис — как в Caramba (один cmp 0x2d).
        assert_eq!(split_trailing_hyphen("a--"), ("a-", "-"));
        // Дефис в середине слова не трогается.
        assert_eq!(split_trailing_hyphen("a-b"), ("a-b", ""));
    }

    #[test]
    fn trailing_hyphen_is_sliced_from_finalized_word() {
        // Критерий приёмки T1.6 (b): 'ghbdtn-' + пробел → конвертируется
        // 'ghbdtn' → 'привет'; дефис остаётся на экране за заменой:
        // 'ghbdtn- ' → 'привет- '.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
            Key::KEY_MINUS,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghbdtn-");

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("handle_event failed");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "hyphenated token must still be converted"
        );
        // Стираются слово + дефис + граница: 8 backspace.
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 8);
        // Перенабирается замена + возвращённый дефис + граница.
        assert_eq!(
            emitted_chars(&events),
            "привет- ".chars().collect::<Vec<char>>()
        );
        assert!(state.token.is_empty());
    }

    #[test]
    fn token_without_trailing_hyphen_keeps_plain_boundary_behavior() {
        // Контроль к (b): без дефиса поведение прежнее — 6 + граница = 7
        // backspace, перенабор 'привет '.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);
        // (enter — граница: 'ghbdtn\n' → 'привет\n')
        let events = log.snapshot();
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет\n".chars().collect::<Vec<char>>()
        );
    }

    #[test]
    fn token_of_only_hyphen_is_dropped_without_conversion() {
        // Токен из одних дефисов слова не содержит: конвертировать нечего,
        // инъекции нет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [Key::KEY_MINUS, Key::KEY_SPACE] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        assert!(log.snapshot().is_empty(), "no conversion may be injected");
        assert!(state.token.is_empty());
    }

    #[test]
    fn double_shift_converts_word_sliced_of_trailing_hyphen() {
        // (b) на ручном пути: DoubleShift после 'ghbdtn-' конвертирует
        // 'ghbdtn' → 'привет', дефис остаётся: 'привет-'.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
            Key::KEY_MINUS,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghbdtn-");

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "double shift must trigger the conversion of the hyphenated word"
        );
        // Слово + дефис, границы нет: 7 backspace.
        assert_eq!(count_backspace_clicks(&events), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет-".chars().collect::<Vec<char>>()
        );
        assert!(state.token.is_empty());
    }

    // --- T1.6 (c): сброс токена при внешней смене раскладки -----------------

    #[test]
    fn mid_token_external_layout_change_resets_token() {
        // Критерий приёмки T1.6 (c): системный свитч мимо демона в середине
        // слова делает слово набранным в двух раскладках — токен сбрасывается,
        // клавиша переадресуется приложению, инъекции нет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        // Контроль: без смены раскладки слово растёт.
        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghb");

        // Внешний системный свитч при истёкшем TTL кэша (T3 (a)): буквенный
        // путь узнаёт о смене через ре-опрос current_layout (sync_layout),
        // буфер токена не сбрасывается сам.
        controller.current = Layout::Ru;
        state.expire_layout_cache();

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_D },
        )
        .expect("handle_event failed");

        assert!(
            state.token.is_empty(),
            "mid-token layout change must reset the token"
        );
        assert!(should_forward, "the triggering key must be forwarded");
        assert!(
            log.snapshot().is_empty(),
            "token reset must not inject anything"
        );
    }

    // --- T3 (a): TTL-кэш раскладки горячего пути ----------------------------

    /// Критерий приёмки T3 (a): при свежем TTL-кэше sync_layout не выполняет
    /// внешний вызов current_layout (DBus/gsettings-спавн не на каждое нажатие
    /// буквы); Cached не трогает и состояние приложения. Force опрашивает
    /// контроллер всегда и обновляет кэш фактической раскладкой.
    #[test]
    fn sync_layout_with_fresh_cache_skips_external_poll() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut controller = PollCountingController {
            current: Layout::EnUs,
            polls: std::cell::Cell::new(0),
        };

        // Первый вызов: кэш пуст — реальный опрос, кэш заполняется.
        let layout = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Cached)
            .expect("sync_layout failed");
        assert_eq!(layout, Layout::EnUs);
        assert_eq!(controller.polls.get(), 1);

        // Свежий кэш: контроллер переключили внешне — Cached-вызов отвечает
        // из кэша, контроллер не дёргается.
        controller.current = Layout::Ru;
        let layout = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Cached)
            .expect("sync_layout failed");
        assert_eq!(
            layout,
            Layout::EnUs,
            "fresh cache must serve the cached layout"
        );
        assert_eq!(
            controller.polls.get(),
            1,
            "fresh cache must not poll the controller"
        );
        assert_eq!(
            app.lock().active_layout,
            Layout::EnUs,
            "cache hit must not touch app state"
        );

        // Force: гарантированный ре-опрос, кэш обновляется фактической раскладкой.
        let layout = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Force)
            .expect("sync_layout failed");
        assert_eq!(layout, Layout::Ru);
        assert_eq!(controller.polls.get(), 2, "Force must poll the controller");
        assert_eq!(app.lock().active_layout, Layout::Ru);

        // После Force-опроса Cached снова отвечает из обновлённого кэша.
        controller.current = Layout::EnUs;
        let layout = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Cached)
            .expect("sync_layout failed");
        assert_eq!(layout, Layout::Ru);
        assert_eq!(controller.polls.get(), 2);
    }

    /// Критерий приёмки T3 (a): по истечении TTL кэш больше не отвечает —
    /// Cached выполняет реальный опрос, кэш и active_layout обновляются.
    #[test]
    fn sync_layout_repolls_after_cache_ttl_expiry() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut controller = PollCountingController {
            current: Layout::EnUs,
            polls: std::cell::Cell::new(0),
        };

        sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Cached)
            .expect("sync_layout failed");
        assert_eq!(controller.polls.get(), 1);

        // TTL истёк (кэш состарен тестовым хелпером) + внешний свитч:
        // Cached обязан выполнить реальный опрос.
        controller.current = Layout::Ru;
        state.expire_layout_cache();
        let layout = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Cached)
            .expect("sync_layout failed");
        assert_eq!(
            layout,
            Layout::Ru,
            "expired cache must repoll the controller"
        );
        assert_eq!(controller.polls.get(), 2);
        assert_eq!(app.lock().active_layout, Layout::Ru);
    }

    /// T3 (a): на границе слова раскладка переопросится ВСЕГДА (Force) — даже
    /// при свежем кэше, который буквенный путь продолжает обслуживать. Внешний
    /// системный свитч внутри TTL-окна пойман перед принятием решения о
    /// Replace: токен сбрасывается, замены нет (гейт T1.6 (c) на дорогом пути).
    #[test]
    fn boundary_forced_layout_poll_resets_token_on_external_change() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghb");

        // Внешний системный свитч при СВЕЖЕМ кэше (expire не вызывался):
        // буквенный путь его не видит — токен продолжает расти.
        controller.current = Layout::Ru;
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_D },
        )
        .expect("handle_event failed");
        assert_eq!(
            state.token, "ghbd",
            "letter path is served by the fresh cache and must keep the token"
        );

        // Граница: Force-переопрос видит фактическую RU — токен сбрасывается,
        // инъекции нет (Enter переадресуется приложению).
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_ENTER,
            },
        )
        .expect("handle_event failed");
        assert!(
            state.token.is_empty(),
            "boundary forced poll must reset the two-layout token"
        );
        assert!(should_forward, "the boundary key must be forwarded");
        assert!(
            log.snapshot().is_empty(),
            "no replacement may be injected after the forced boundary poll"
        );
    }

    // --- T3 (d): растущий интервал verify-поллинга --------------------------

    /// Шаг verify-петли растёт 10→25→50 мс и выходит на плато 50 мс до
    /// дедлайна: при неуспехе композитор долбится реже (аудит C16).
    #[test]
    fn verify_poll_delay_grows_from_10_to_50_ms_and_caps() {
        assert_eq!(verify_poll_delay(0), Duration::from_millis(10));
        assert_eq!(verify_poll_delay(1), Duration::from_millis(25));
        assert_eq!(verify_poll_delay(2), Duration::from_millis(50));
        assert_eq!(verify_poll_delay(3), Duration::from_millis(50));
        assert_eq!(verify_poll_delay(10), Duration::from_millis(50));
    }

    #[test]
    fn replace_last_token_erases_only_past_common_prefix() {
        // «привvт» → «привет»: начало совпадает («прив», префикс 4), поэтому
        // стирается только хвост «vт»: old_len 6 − prefix 4 = 2 backspace,
        // перенабор — только «ет».
        let events = run_replace_last_token("привvт", None, "привет");

        let erasure = erasure_phase(&events);
        assert_eq!(count_backspace_clicks(erasure), 2);
        assert!(
            erasure.iter().all(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(_) | RecordedEvent::EmitKeyRelease(_)
            )),
            "erasure phase must contain only backspace clicks"
        );
        assert_eq!(emitted_chars(&events), vec!['е', 'т']);
    }

    #[test]
    fn replace_last_token_zero_prefix_erases_whole_token() {
        // ghbdtn → привет: общий префикс пуст (0), стираются все 6 символов,
        // перенабирается слово целиком.
        let events = run_replace_last_token("ghbdtn", None, "привет");

        let erasure = erasure_phase(&events);
        assert_eq!(count_backspace_clicks(erasure), 6);
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
    }

    #[test]
    fn replace_last_token_boundary_shares_prefix_accounting() {
        // «привvт » → «привет »: граница входит в сравнение наравне с токеном,
        // отдельного «+1 backspace» для неё больше нет: (6 + 1) − 4 = 3 клика
        // («vт» и пробел), перенабор — «ет ».
        let events = run_replace_last_token("привvт", Some(' '), "привет");

        let erasure = erasure_phase(&events);
        assert_eq!(count_backspace_clicks(erasure), 3);
        assert_eq!(emitted_chars(&events), vec!['е', 'т', ' ']);
    }

    #[test]
    fn replace_last_token_sends_no_backspaces_when_old_is_prefix_of_new() {
        // «прив» → «привет»: старое слово целиком — общий префикс (4),
        // стирать нечего (0 backspace), вводится только хвост «ет».
        let events = run_replace_last_token("прив", None, "привет");

        assert_eq!(count_backspace_clicks(&events), 0);
        assert_eq!(emitted_chars(&events), vec!['е', 'т']);
    }

    #[test]
    fn replace_last_token_retypes_nothing_when_new_is_prefix_of_old() {
        // «спасибо» → «спа»: новый текст — префикс старого (префикс 3), хвост
        // нового пуст: только стирание, 7 − 3 = 4 backspace, без ввода.
        let events = run_replace_last_token("спасибо", None, "спа");

        assert_eq!(count_backspace_clicks(&events), 4);
        assert!(emitted_chars(&events).is_empty());
    }

    // --- K12c: LED-факт CapsLock для инъекции замены ------------------------

    #[test]
    fn injection_caps_lock_prefers_led_fact_over_tracked() {
        // Tracked-модель рассинхронизирована (CapsLock переключён системным
        // хоткеем мимо KEY_CAPSLOCK-события): LED-факт приоритетен в обе
        // стороны.
        let mut state = RuntimeState::new(Layout::EnUs);
        state.modifiers.caps_lock = true;
        state.caps_lock_probe = || Some(false);
        assert!(!effective_injection_caps_lock(&state));

        let mut state = RuntimeState::new(Layout::EnUs);
        state.caps_lock_probe = || Some(true);
        assert!(effective_injection_caps_lock(&state));
    }

    #[test]
    fn injection_caps_lock_falls_back_to_tracked_without_led_fact() {
        // Факт недоступен (RuntimeState::new ставит заглушку None — unit-среда
        // не открывает /dev/input): инъекция по tracked-модели, прежнее
        // поведение.
        let mut state = RuntimeState::new(Layout::EnUs);
        state.modifiers.caps_lock = true;
        assert!(effective_injection_caps_lock(&state));
        state.modifiers.caps_lock = false;
        assert!(!effective_injection_caps_lock(&state));
    }

    #[test]
    fn boundary_replacement_injects_with_led_fact_not_tracked_caps() {
        // Критерий приёмки K12c: tracked=false, LED-факт Some(true) —
        // рассинхрон «CapsLock включён мимо демона». Инъекция замены обязана
        // идти по факту: кейстроки перенабора собираются с caps_lock=true, и
        // на строчных буквах они несут Shift (shift ^ caps = 0 на стороне
        // композитора), а не остаются без Shift — что и возводило все буквы
        // замены в верхний регистр.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.caps_lock_probe = || Some(true);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert!(
            !events.is_empty(),
            "Enter must trigger replacement injection"
        );
        let batches: Vec<&[KeyStroke]> = events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => Some(strokes.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(
            batches.len(),
            1,
            "with K11 the whole retype must be one emit_keystrokes batch"
        );
        assert_eq!(
            emitted_chars_with_caps(&events, true),
            "привет\n".chars().collect::<Vec<char>>(),
            "keystrokes must resolve to the replacement text under the LED caps fact"
        );
        for stroke in batches[0] {
            if key_to_char(Layout::Ru, stroke.key, stroke.shift, true)
                .is_some_and(char::is_alphabetic)
            {
                assert!(
                    stroke.shift,
                    "alpha keystroke must carry shift under the LED fact (caps=true), \
                     not the desynced tracked state"
                );
            }
        }
    }

    #[test]
    fn verify_retry_performs_replacement_when_first_switch_does_not_apply() {
        // Первый switch_to не меняет раскладку, повторный — меняет: замена
        // выполняется (критерий приёмки T1.4).
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = FlakyLayoutController {
            log: log.clone(),
            stuck_switches: 1,
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: None,
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision: counter.load(Ordering::Acquire),
            race_policy: RacePolicy::Defer,
        })
        .expect("retry must confirm the layout switch and perform the replacement");

        let events = log.snapshot();
        let switch_count = events
            .iter()
            .filter(|event| matches!(event, RecordedEvent::SwitchTo(Layout::Ru)))
            .count();
        assert_eq!(
            switch_count, 2,
            "initial switch plus exactly one retry expected"
        );
        assert_eq!(count_backspace_clicks(&events), 6);
        assert_eq!(
            emitted_chars(&events),
            "привет".chars().collect::<Vec<_>>(),
            "replacement must be retyped after the confirmed switch"
        );
    }

    #[test]
    fn verify_exhaustion_cancels_replacement_without_any_injection() {
        // Раскладка не применяется ни при одной попытке: замена отменяется —
        // ни backspace, ни символы не инжектируются (критерий приёмки T1.4).
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = FlakyLayoutController {
            log: log.clone(),
            stuck_switches: 10,
            current: Layout::EnUs,
        };
        let timings = SwitchTimings {
            verify_timeout: Duration::from_millis(20),
            num_retries: 2,
            retry_delay: Duration::from_millis(1),
            ..test_timings()
        };
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        let result = replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: None,
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings,
            physical_press_counter: &counter,
            press_counter_at_decision: counter.load(Ordering::Acquire),
            race_policy: RacePolicy::Defer,
        });

        let error = result.expect_err("verify must fail when the layout never changes");
        let message = error.to_string();
        assert!(
            message.contains("ru") && message.contains("not confirmed"),
            "error must name the unconfirmed target layout: {message}"
        );

        let events = log.snapshot();
        let switch_count = events
            .iter()
            .filter(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .count();
        assert_eq!(switch_count, 3, "initial switch plus num_retries retries");
        assert!(
            emitted_chars(&events).is_empty(),
            "no character may be injected after verify exhaustion"
        );
        assert_eq!(
            count_backspace_clicks(&events),
            0,
            "replacement must be cancelled before erasure starts"
        );
    }

    #[test]
    fn verify_exhaustion_sets_last_error_and_counts_backend_failure() {
        // Автозамена по границе: раскладка не подтверждается — last_error,
        // stats.backend_failures, инъекции нет; тайминги берутся из конфига
        // (усечённые verify-настройки делают тест быстрым и фиксируют число
        // попыток).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.engine.timings.layout_switch_verify_timeout_ms = 20;
        config.engine.timings.layout_switch_num_retries = 1;
        config.engine.timings.layout_switch_retry_delay_ms = 1;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = FlakyLayoutController {
            log: log.clone(),
            stuck_switches: 10,
            current: Layout::EnUs,
        };

        // «ghbdtn» + пробел → Replace с целевой раскладкой ru.
        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
            Key::KEY_SPACE,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        let guard = app.lock();
        assert_eq!(
            guard.stats.backend_failures, 1,
            "verify exhaustion must be counted as a backend failure"
        );
        let last_error = guard
            .last_error
            .as_deref()
            .expect("verify exhaustion must set last_error");
        assert!(
            last_error.contains("ru"),
            "last_error must name the target layout: {last_error}"
        );
        drop(guard);

        let events = log.snapshot();
        let switch_count = events
            .iter()
            .filter(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .count();
        assert_eq!(switch_count, 2, "1 + layout_switch_num_retries from config");
        assert!(emitted_chars(&events).is_empty());
        assert_eq!(count_backspace_clicks(&events), 0);
        assert!(state.token.is_empty());
    }

    // --- Стейт-машина DoubleShift (T1.5): тайминги из конфига ---------------

    /// Момент `ms` мс после начала сценария (тесты передают время явно).
    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// Тайминги DoubleShift, ослабленные настолько, что реальные задержки
    /// планировщика не влияют на исход: проверяется только сам факт
    /// прохождения таймингов конфига в стейт-машину.
    fn loose_timings_config() -> AppConfig {
        let mut config = AppConfig::default();
        config.hotkeys.timings.splitshift_window_ms = 5000;
        config.hotkeys.timings.splitshift_min_gap_ms = 1;
        config.hotkeys.timings.splitshift_hold_cancel_ms = 5000;
        config
    }

    /// Полный тап Shift через handle_event: нажатие, пауза `hold`, отпускание.
    fn shift_tap(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        hold: Duration,
    ) {
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled");
        thread::sleep(hold);
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift release must be handled");
    }

    #[test]
    fn check_double_shift_phase_mapping_and_default_boundaries() {
        // Фазы: нажатие заводит тап, автоповтор игнорируется, отпускание не
        // срабатывает, жест распознаётся на нажатии второго тапа.
        let timings = SplitShiftTimings::from_config(&HotkeyTimings::default());
        let base = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);

        assert!(!state.check_double_shift(KeyPhase::Press, at(base, 0), &timings));
        assert!(!state.check_double_shift(KeyPhase::Repeat, at(base, 30), &timings));
        assert!(!state.check_double_shift(KeyPhase::Release, at(base, 50), &timings));
        // Пауза 100 мс (min_gap из дефолтного конфига) — жест срабатывает.
        assert!(state.check_double_shift(KeyPhase::Press, at(base, 150), &timings));
        // Отпускание второго тапа не срабатывает повторно.
        assert!(!state.check_double_shift(KeyPhase::Release, at(base, 200), &timings));
    }

    #[test]
    fn check_double_shift_honours_configured_hold_cancel() {
        // Удержание 750 мс (hold_cancel из дефолтного конфига) отменяет жест:
        // следующий тап не срабатывает как второй.
        let timings = SplitShiftTimings::from_config(&HotkeyTimings::default());
        let base = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);

        assert!(!state.check_double_shift(KeyPhase::Press, at(base, 0), &timings));
        assert!(!state.check_double_shift(KeyPhase::Release, at(base, 750), &timings));
        assert!(
            !state.check_double_shift(KeyPhase::Press, at(base, 850), &timings),
            "a 750 ms hold must cancel the gesture"
        );
    }

    #[test]
    fn double_shift_converts_last_word_within_configured_window() {
        // Критерий приёмки T1.5: жест срабатывает, тайминги берутся из
        // конфига (окно 5000 мс, min_gap 1 мс), и — главное — тапы Shift не
        // сбрасывают буфер токена, поэтому конвертируется слово 'ghbdtn'.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghbdtn");

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");
        // Отпускание второго тапа подавлено (consumed release).
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "double shift must trigger the last-word conversion"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
    }

    #[test]
    fn double_shift_second_tap_outside_configured_window_is_ignored() {
        // Окно из конфига (50 мс) истекло: пауза >= 80 мс между тапами не
        // срабатывает, токен сохраняется (тапы Shift его не сбрасывают).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_window_ms = 50;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(80));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("late second tap must be handled");

        assert!(
            log.snapshot().is_empty(),
            "second tap beyond the configured window must not convert"
        );
        assert_eq!(state.token, "ghbdtn", "shift taps must keep the token");
    }

    #[test]
    fn double_shift_taps_faster_than_configured_min_gap_are_ignored() {
        // min_gap из конфига (2000 мс): пауза ~2 мс между тапами — дребезг,
        // жест не срабатывает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_min_gap_ms = 2000;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("too-fast second tap must be handled");

        assert!(
            log.snapshot().is_empty(),
            "taps faster than the configured min_gap must not convert"
        );
        assert_eq!(state.token, "ghbdtn");
    }

    #[test]
    fn double_shift_hold_longer_than_configured_limit_cancels_gesture() {
        // hold_cancel из конфига (1 мс): удержание ~2 мс — уже не тап,
        // последующее нажатие начинает новую последовательность.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_hold_cancel_ms = 1;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("post-hold tap must be handled");

        assert!(
            log.snapshot().is_empty(),
            "a hold beyond the configured hold_cancel must cancel the gesture"
        );
        assert_eq!(state.token, "ghbdtn");
    }

    #[test]
    fn double_shift_other_key_between_taps_cancels_gesture() {
        // Критерий приёмки T1.5: чужая клавиша между тапами отменяет жест
        // (дефолтный конфиг; пауз нет, так что без отмены нажатия были бы
        // отсечены min_gap — проверяем именно отмену чужой клавишей).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
            // Чужая клавиша между тапами.
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        ] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                event,
            )
            .expect("handle_event failed");
        }

        assert!(
            log.snapshot().is_empty(),
            "a key between taps must cancel the double shift"
        );
    }

    #[test]
    fn double_shift_flag_off_disables_the_gesture() {
        // Критерий приёмки K15: features.double_shift_enabled = false — жест
        // не трекается вовсе: та же последовательность тапов Shift, что
        // конвертирует слово при включённом флаге, ничего не делает.
        // Shift ведёт себя как обычный модификатор: токен сохраняется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.features.double_shift_enabled = false;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);

        // Полный жест: тап (нажатие+отпускание), пауза в окне, второй тап.
        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");

        assert!(
            log.snapshot().is_empty(),
            "disabled double shift must not convert"
        );
        assert_eq!(
            state.token, "ghbdtn",
            "shift must behave as a plain modifier and keep the token"
        );
    }

    #[test]
    fn double_shift_flag_off_skips_singleshift_tracking() {
        // K15: при выключенном жесте тапы Shift не кормят и вторую
        // стейт-машину — одиночный тап (singleshift включён) не срабатывает
        // ни на истечении окна, ни на следующем событии.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = single_shift_config(50);
        config.features.double_shift_enabled = false;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(80));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");
        // Событие после истечения окна: распознанного жеста нет, буква
        // просто дописывается к несброшенному токену.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");

        assert!(
            log.snapshot().is_empty(),
            "disabled double shift must not feed singleshift"
        );
        assert_eq!(
            state.token, "ghbdtnx",
            "no conversion, no token reset: shift taps kept the token"
        );
    }

    // --- Стейт-машина SingleShift (T3.3, Д4) -------------------------------

    /// Конфиг для тестов одиночного тапа: тайминги DoubleShift ослаблены
    /// (реальные паузы планировщика не влияют), флаг singleshift включён,
    /// окно ожидания второго тапа задаётся тестом.
    fn single_shift_config(window_ms: u64) -> AppConfig {
        let mut config = loose_timings_config();
        config.features.singleshift = true;
        config.features.singleshift_window_ms = window_ms;
        config
    }

    /// Полный тап Shift (нажатие + отпускание с паузой `hold`).
    fn single_shift_tap(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled");
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift release must be handled");
    }

    /// Набирает 'ghbdtn' посимвольно.
    fn type_ghbdtn(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            handle_event(
                app.clone(),
                controller,
                injector,
                state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "ghbdtn");
    }

    /// Число сработавших конвертаций (переключений раскладки) в журнале.
    fn count_layout_switches(events: &[RecordedEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .count()
    }

    #[test]
    fn single_shift_fires_after_window_expiry_when_enabled() {
        // Критерий приёмки T3.3: одиночный тап срабатывает при включённом
        // флаге — на истечении окна (50 мс) слово 'ghbdtn' переносится в
        // противоположную раскладку (EN -> RU) механикой replace_last_token.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        assert!(
            log.snapshot().is_empty(),
            "nothing must fire before the window expires"
        );
        assert_eq!(state.token, "ghbdtn", "the tap must keep the token");

        thread::sleep(Duration::from_millis(80));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");

        let events = log.snapshot();
        assert_eq!(
            count_layout_switches(&events),
            1,
            "single tap must convert once"
        );
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "target layout must be opposite of the token layout"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert_eq!(count_backspace_clicks(&events), 6);
        assert!(state.token.is_empty(), "converted token must be cleared");
        assert_eq!(app.lock().active_layout, Layout::Ru);
    }

    #[test]
    fn single_shift_fires_before_next_event_after_window() {
        // Событие, пришедшее после истечения окна (буква следующего слова),
        // не отменяет распознанный жест: конвертация выполняется до его
        // обработки, буква начинает новый токен.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(80));

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");

        let events = log.snapshot();
        assert_eq!(count_layout_switches(&events), 1);
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // Буква после конвертации начинает новый токен уже в целевой
        // раскладке: система переключена на RU, KEY_X даёт 'ч'.
        assert_eq!(
            state.token, "ч",
            "the letter after expiry must start a new token"
        );
    }

    #[test]
    fn single_shift_flag_off_disables_the_gesture() {
        // Критерий приёмки T3.3: singleshift=false выключает жест — тап,
        // истечение окна и опрос не конвертируют ничего, токен сохраняется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.features.singleshift = false;
        config.features.singleshift_window_ms = 50;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(80));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");

        assert!(
            log.snapshot().is_empty(),
            "disabled singleshift must not convert"
        );
        assert_eq!(state.token, "ghbdtn");
    }

    #[test]
    fn double_shift_still_converts_with_singleshift_enabled() {
        // Критерий приёмки T3.3: двойной тап по-прежнему конвертирует, и
        // одиночный жест после него не срабатывает повторно (конфликт —
        // в пользу двойного).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(5000), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");

        let events = log.snapshot();
        assert_eq!(
            count_layout_switches(&events),
            1,
            "double shift must convert once"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());

        // После истечения окна одиночного тапа повторной конвертации нет.
        thread::sleep(Duration::from_millis(30));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");
        assert_eq!(
            count_layout_switches(&log.snapshot()),
            1,
            "the pending single tap must be cancelled by the double shift"
        );
    }

    // --- K10: DoubleShift над выделением ------------------------------------

    /// Заглушка чтения selection: пустой primary selection.
    fn selection_reader_empty() -> ClipboardResult<Option<String>> {
        Ok(None)
    }

    /// Заглушка: непустой primary selection. Текст «1234» решение движка
    /// оставляет как есть (нет кандидатов замены в обеих раскладках), поэтому
    /// ConvertSelection-путь в тесте не выполняет ни запись буферов обмена,
    /// ни инъекцию — только маршрутизацию и статистику.
    fn selection_reader_digits() -> ClipboardResult<Option<String>> {
        Ok(Some("1234".to_string()))
    }

    #[test]
    fn doubleshift_selection_path_choice_is_pure_function_of_len_and_flag() {
        // K10 (c): выбор пути — чистая функция от (selection_len, flag).
        // Флаг off — всегда слово, какой бы selection ни был прочитан.
        assert!(!doubleshift_uses_selection_path(0, false));
        assert!(!doubleshift_uses_selection_path(1, false));
        assert!(!doubleshift_uses_selection_path(42, false));
        // Флаг on + пустой selection — слово.
        assert!(!doubleshift_uses_selection_path(0, true));
        // Флаг on + непустой selection — выделение.
        assert!(doubleshift_uses_selection_path(1, true));
        assert!(doubleshift_uses_selection_path(42, true));
    }

    #[test]
    fn doubleshift_flag_off_converts_last_word_without_reading_selection() {
        // K10 (c): флаг off — всегда конвертация последнего слова; primary
        // selection не читается вовсе (чтение паникует — заглушка-канарейка).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.features.doubleshift_selection = false;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("primary selection must not be read when doubleshift_selection is off")
        };
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "ghbdtn");

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "flag off: double shift must convert the last word"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
    }

    /// K12 (a): drag ЛКМ через handle_event — нажатие (граница слова) и
    /// отпускание (маркер завершения drag'а для эвристики свежести
    /// выделения).
    fn mouse_drag(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        for event in [
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        ] {
            handle_event(app.clone(), controller, injector, state, event)
                .expect("mouse event must be handled");
        }
    }

    #[test]
    fn selection_input_active_pure_matrix() {
        // K12 (a): активность выделения — чистая функция свежести ввода.
        // Активно ТОЛЬКО если drag-end есть, не старше окна и самое свежее
        // из трекинговых событий ввода.
        let now = Instant::now();
        // Drag-end только что, клавиатуры не было — активно.
        assert!(selection_input_active(
            Some(now),
            None,
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
        // Drag-end внутри окна (1.9 с назад) — активно.
        assert!(selection_input_active(
            Some(now - Duration::from_millis(1900)),
            None,
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
        // Drag-end ровно на границе окна — уже неактивно.
        assert!(!selection_input_active(
            Some(now - SELECTION_FRESHNESS_WINDOW),
            None,
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
        // Drag'а не было вовсе — неактивно: вечное primary ничего не значит.
        assert!(!selection_input_active(
            None,
            None,
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
        // Drag был, но позже было клавиатурное нажатие — неактивно
        // (пользователь уже печатает).
        let drag = now - Duration::from_millis(100);
        let keyboard_after_drag = now - Duration::from_millis(50);
        assert!(!selection_input_active(
            Some(drag),
            Some(keyboard_after_drag),
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
        // Drag позже клавиатурного нажатия — активно.
        let keyboard_before_drag = now - Duration::from_millis(150);
        assert!(selection_input_active(
            Some(drag),
            Some(keyboard_before_drag),
            now,
            SELECTION_FRESHNESS_WINDOW
        ));
    }

    #[test]
    fn is_modifier_key_covers_modifier_pairs() {
        // K12 (a): модификаторы (включая тапы Shift самих жестов) — не
        // клавиатурная активность; буквенные и служебные клавиши — активность.
        for key in [
            Key::KEY_LEFTSHIFT,
            Key::KEY_RIGHTSHIFT,
            Key::KEY_LEFTCTRL,
            Key::KEY_RIGHTCTRL,
            Key::KEY_LEFTALT,
            Key::KEY_RIGHTALT,
            Key::KEY_LEFTMETA,
            Key::KEY_RIGHTMETA,
        ] {
            assert!(is_modifier_key(key), "{} must be a modifier", key.code());
        }
        for key in [
            Key::KEY_A,
            Key::KEY_SPACE,
            Key::KEY_BACKSPACE,
            Key::KEY_ENTER,
            Key::KEY_CAPSLOCK,
        ] {
            assert!(!is_modifier_key(key), "{} must not be a modifier", key.code());
        }
    }

    #[test]
    fn doubleshift_flag_on_empty_selection_converts_last_word() {
        // K10: флаг on + пустой primary selection — обычная конвертация
        // последнего слова. K12 (a): выделение активно (свежий drag-end
        // моделируется напрямую — реальный drag очистил бы токен), но
        // content пуст — маршрут в слово.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = selection_reader_empty;
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Свежий drag-end «только что» без клавиатурной активности после.
        state.mouse_drag_end = Some(Instant::now());
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "empty selection must fall back to the last-word conversion"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
        // Пустой selection не дошёл до ConvertSelection-пути.
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn doubleshift_flag_on_selection_read_failure_falls_back_to_last_word() {
        // K10: флаг on + ошибка чтения selection (на хосте без xclip/xsel/
        // wl-paste) — жест не теряется: конвертация последнего слова.
        // K12 (a): выделение активно (свежий drag-end моделируется напрямую).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || Err(ClipboardError::NotAvailable);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        state.mouse_drag_end = Some(Instant::now());
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "failed selection read must fall back to the last-word conversion"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn doubleshift_flag_on_nonempty_selection_takes_selection_path() {
        // K10: флаг on + непустой primary selection — ConvertSelection-путь:
        // набранное слово НЕ конвертируется (ни switch_to, ни инъекции),
        // маршрут фиксируется статистикой конвертаций выделения, токен
        // сброшен. «1234» решение движка оставляет как есть — запись буферов
        // обмена и инъекция в тесте не выполняются.
        //
        // K12 (a): реальный drag ЛКМ перед жестом (типовой сценарий
        // «набрал слово → выделил текст → DoubleShift»); тапы Shift самого
        // жеста не считаются клавиатурной активностью и не «состаривают»
        // выделение (иначе путь выделения был бы недостижим).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = selection_reader_digits;
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "ghbdtn");

        mouse_drag(&app, &mut controller, &mut injector, &mut state);
        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        assert!(
            log.snapshot().is_empty(),
            "selection path must not convert the typed word (no switch_to, no injection)"
        );
        assert!(
            state.token.is_empty(),
            "the gesture consumed the token situation: buffer cleared"
        );
        assert_eq!(
            app.lock().stats.selected_text_conversions,
            1,
            "non-empty selection must go through the ConvertSelection path"
        );
    }

    #[test]
    fn doubleshift_keyboard_press_after_drag_converts_last_word() {
        // K12 (a): drag был недавно, но после него шёл набор — клавиатурное
        // нажатие свежее drag'а, выделение неактивно: вечное primary не
        // перехватывает жест, конвертируется последнее слово (canary-читатель
        // паникует при любой попытке чтения).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("stale selection must not be read after keyboard activity")
        };
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        mouse_drag(&app, &mut controller, &mut injector, &mut state);
        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "ghbdtn");

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "keyboard activity after the drag must route the gesture to the word path"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn doubleshift_stale_drag_converts_last_word() {
        // K12 (a): drag-end старше окна свежести (2 с) — выделение неактивно
        // даже без клавиатурной активности после него: вечное primary не
        // перехватывает жест (canary-читатель паникует при чтении).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("selection older than the freshness window must not be read")
        };
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Drag три секунды назад; клавиатурной активности после него нет
        // (изолируем именно окно свежести).
        state.mouse_drag_end = Some(Instant::now() - Duration::from_secs(3));
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "a stale drag must route the gesture to the word path"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn single_shift_second_tap_in_window_resolves_in_favor_of_double() {
        // Конфликт (T3.3): второй тап пришёл в окно одиночного жеста, но за
        // окном двойного (окно двойного 10 мс < пауза 30 мс < окно
        // одиночного 100 мс) — двойной не сработал, одиночный отменён,
        // конвертации нет. Завершение тапа 2 начинается новый жест, который
        // гасится следующей клавишей: ничего не конвертируется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = single_shift_config(100);
        config.hotkeys.timings.splitshift_window_ms = 10;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(30));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");
        assert!(
            log.snapshot().is_empty(),
            "a second tap inside the single window must not fire anything"
        );

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");
        // Чужая клавиша гасит жест, начатый вторым тапом.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");
        thread::sleep(Duration::from_millis(150));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");

        assert!(
            log.snapshot().is_empty(),
            "no gesture may fire when the second tap lands between the windows"
        );
        assert_eq!(state.token, "ghbdtnx");
    }

    #[test]
    fn single_shift_next_keypress_within_window_cancels() {
        // Другая клавиша между тапом и истечением окна (набор следующего
        // слова, заглавной буквы) отменяет жест: конвертировать «последнее
        // слово» после изменения токена нельзя.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");
        thread::sleep(Duration::from_millis(80));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");

        assert!(
            log.snapshot().is_empty(),
            "a keypress inside the window must cancel the gesture"
        );
        assert_eq!(state.token, "ghbdtnx");
    }

    #[test]
    fn single_shift_skips_layout_switch_when_word_is_identical_in_target() {
        // Слово, выглядящее в целевой раскладке так же (цифры), не
        // конвертируется: смену раскладки системы жест не выполняет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        for key in [Key::KEY_1, Key::KEY_2, Key::KEY_3] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "123");

        single_shift_tap(&app, &mut controller, &mut injector, &mut state);
        thread::sleep(Duration::from_millis(80));
        poll_single_shift_expiry(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Instant::now(),
        )
        .expect("expiry poll must not fail");

        assert!(
            log.snapshot().is_empty(),
            "digits have no layout to switch: nothing must be injected"
        );
        assert_eq!(state.token, "123", "unchanged token must be kept");
    }

    // ---- T4.1: смена активного окна (фокус) ----

    use std::sync::atomic::AtomicBool;

    use super::ActiveWindowContext;
    use myswitcher_core::FieldKind;

    /// Демон с дефолтным конфигом для тестов обработчика фокуса.
    fn focus_test_app(temp: &std::path::Path) -> Arc<Mutex<DaemonApp>> {
        let paths = test_daemon_paths(temp);
        paths.ensure().expect("failed to create test dirs");
        Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths,
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ))
    }

    /// Состояние с флагом наблюдателя фокуса (T4.1) и набранным словом.
    fn focus_test_state(flag: Arc<AtomicBool>) -> RuntimeState {
        let mut state =
            RuntimeState::with_focus_tracking(Layout::EnUs, flag, Arc::new(AtomicU64::new(0)));
        state.token = "pr".to_string();
        state.token_window = Some(ActiveWindowContext {
            app_name: Some("old-app".to_string()),
            window_class: Some("OldApp".to_string()),
            field_kind: FieldKind::Normal,
        });
        state
    }

    #[test]
    fn focus_change_resets_token_and_window_context() {
        // Дефолтный конфиг: switch_to_en_on_focus выключен — смена окна
        // только сбрасывает слово, раскладку не трогает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag.clone());
        let log = EventLog::default();
        let mut controller = RecordingLayoutController::new(log.clone());
        controller
            .switch_to(Layout::Ru)
            .expect("setup switch failed");
        let events_after_setup = log.snapshot();

        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert!(
            state.token.is_empty(),
            "token must be reset on focus change"
        );
        assert!(
            state.token_window.is_none(),
            "window context must be reset on focus change"
        );
        assert_eq!(
            log.snapshot(),
            events_after_setup,
            "switch_to_en_on_focus is off: no layout switch expected"
        );
        assert_eq!(
            controller.current_layout().expect("layout query failed"),
            Layout::Ru
        );
    }

    #[test]
    fn consume_focus_change_without_event_is_noop() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag);
        let mut controller = RecordingLayoutController::new(EventLog::default());

        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert_eq!(state.token, "pr", "no focus event: token must be kept");
        assert!(state.token_window.is_some(), "no focus event: context kept");
    }

    #[test]
    fn switch_to_en_on_focus_switches_layout_to_en() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());
        app.lock().config.features.switch_to_en_on_focus = true;

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag.clone());
        let log = EventLog::default();
        let mut controller = RecordingLayoutController::new(log.clone());
        controller
            .switch_to(Layout::Ru)
            .expect("setup switch failed");
        let events_after_setup = log.snapshot();

        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert!(state.token.is_empty());
        assert_eq!(
            log.snapshot(),
            {
                let mut expected = events_after_setup.clone();
                expected.push(RecordedEvent::SwitchTo(Layout::EnUs));
                expected
            },
            "flag must force exactly one switch to EnUs"
        );
        assert_eq!(
            controller.current_layout().expect("layout query failed"),
            Layout::EnUs
        );
        assert_eq!(app.lock().active_layout, Layout::EnUs);
    }

    #[test]
    fn switch_to_en_on_focus_skips_when_already_en() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());
        app.lock().config.features.switch_to_en_on_focus = true;

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag.clone());
        let log = EventLog::default();
        let mut controller = RecordingLayoutController::new(log.clone());
        let events_after_setup = log.snapshot();

        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert!(
            log.snapshot() == events_after_setup,
            "already in EnUs: no redundant layout switch"
        );
    }

    /// Обработчик события встроен в цикл ввода: смена окна между нажатиями
    /// сбрасывает токен до обработки следующей клавиши.
    #[test]
    fn focus_change_resets_token_before_next_keystroke() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = RuntimeState::with_focus_tracking(
            Layout::EnUs,
            flag.clone(),
            Arc::new(AtomicU64::new(0)),
        );
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        for key in [Key::KEY_P, Key::KEY_R] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
        assert_eq!(state.token, "pr");

        // Смена активного окна (Alt-Tab) и продолжение набора: слово из
        // прежнего окна не должно выжить.
        state.mark_focus_changed();
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_P },
        )
        .expect("handle_event failed");
        assert_eq!(
            state.token, "p",
            "focus change must reset the token before the keystroke"
        );
    }

    // ---- T4.2: профили приложений (персональные задержки) ----

    fn profile_config(match_str: &str, injection_ms: u64, layout_switch_ms: u64) -> AppConfig {
        let mut config = AppConfig::default();
        // Глобальные тайминги, отличимые от профильных.
        config.engine.timings.per_char_delay_ms = 5;
        config.engine.timings.layout_activation_to_backspaces_ms = 10;
        config.app_profiles = vec![AppProfile {
            r#match: match_str.to_string(),
            injection_delay_ms: injection_ms,
            layout_switch_delay_ms: layout_switch_ms,
        }];
        config
    }

    fn window_context(window_class: Option<&str>, app_name: Option<&str>) -> ActiveWindowContext {
        ActiveWindowContext {
            window_class: window_class.map(str::to_string),
            app_name: app_name.map(str::to_string),
            field_kind: FieldKind::Normal,
        }
    }

    #[test]
    fn app_profile_overrides_injection_and_layout_switch_delays() {
        // Критерий приёмки T4.2: профиль меняет тайминги для матчящегося
        // класса окна; переопределяются только две задержки, остальные —
        // глобальный [engine.timings].
        let config = profile_config("kitty", 40, 33);
        let timings =
            SwitchTimings::for_window(&config, Some(&window_context(Some("kitty"), None)));

        assert_eq!(timings.per_char_delay, Duration::from_millis(40));
        assert_eq!(
            timings.layout_activation_to_backspaces,
            Duration::from_millis(33)
        );
        assert_eq!(
            timings.backspaces_to_retyping,
            Duration::from_millis(config.engine.timings.backspaces_to_retyping_ms)
        );
        assert_eq!(
            timings.verify_timeout,
            Duration::from_millis(config.engine.timings.layout_switch_verify_timeout_ms)
        );
        assert_eq!(
            timings.num_retries,
            config.engine.timings.layout_switch_num_retries
        );
        assert_eq!(
            timings.retry_delay,
            Duration::from_millis(config.engine.timings.layout_switch_retry_delay_ms)
        );
    }

    #[test]
    fn app_profile_matches_by_class_or_app_name_substring() {
        // Матч — подстрока window_class/app_name (lowercase): матчатся и
        // точный класс, и составной, и имя приложения.
        let config = profile_config("kitty", 40, 33);
        for window in [
            window_context(Some("kitty"), None),
            window_context(Some("org.kitty.Kitty"), None),
            window_context(None, Some("kitty-term")),
            window_context(Some("Alacritty"), Some("kitty")),
        ] {
            let timings = SwitchTimings::for_window(&config, Some(&window));
            assert_eq!(
                timings.per_char_delay,
                Duration::from_millis(40),
                "profile must apply for window {window:?}"
            );
        }
    }

    #[test]
    fn window_without_matching_profile_keeps_global_timings() {
        // Критерий приёмки T4.2: без матча — глобальные engine.timings.
        let config = profile_config("kitty", 40, 33);
        for window in [
            None,
            Some(window_context(Some("Alacritty"), Some("alacritty"))),
        ] {
            let timings = SwitchTimings::for_window(&config, window.as_ref());
            assert_eq!(
                timings.per_char_delay,
                Duration::from_millis(5),
                "global per_char_delay must hold for window {window:?}"
            );
            assert_eq!(
                timings.layout_activation_to_backspaces,
                Duration::from_millis(10),
                "global layout delay must hold for window {window:?}"
            );
        }
    }

    #[test]
    fn first_matching_app_profile_wins() {
        let config = AppConfig {
            app_profiles: vec![
                AppProfile {
                    r#match: "kit".to_string(),
                    injection_delay_ms: 11,
                    layout_switch_delay_ms: 12,
                },
                AppProfile {
                    r#match: "kitty".to_string(),
                    injection_delay_ms: 21,
                    layout_switch_delay_ms: 22,
                },
            ],
            ..AppConfig::default()
        };

        let timings =
            SwitchTimings::for_window(&config, Some(&window_context(Some("kitty"), None)));
        assert_eq!(timings.per_char_delay, Duration::from_millis(11));
        assert_eq!(
            timings.layout_activation_to_backspaces,
            Duration::from_millis(12)
        );
    }

    #[test]
    fn app_profile_layout_switch_delay_applies_on_the_replace_path() {
        // E2E по нижней границе: профиль kitty задаёт паузу активации
        // раскладки на replace-пути. thread::sleep спит не меньше заданного,
        // поэтому профильные 40 мс layout_switch_delay дают гарантированные
        // 40 мс. С K11 перенабор уходит ОДНИМ батчем emit_keystrokes:
        // посимвольный per_char_delay (профильная injection_delay) перенабор
        // больше не замедляет — тайминги replace-пути действуют только вокруг
        // фаз; injection_delay остаётся в SwitchTimings для selection-пути
        // (до T6/K12a).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(profile_config("kitty", 20, 40), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        // Первая буква захватывает реальный контекст окна (в тестах — None);
        // пока токен непуст, capture_window_context больше не вызывается, так
        // что подставленное окно kitty доживает до границы-Enter.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_G },
        )
        .expect("handle_event failed");
        state.token_window = Some(window_context(Some("kitty"), Some("kitty")));
        for key in [Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        let started = Instant::now();
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_ENTER,
            },
        )
        .expect("handle_event failed");
        let elapsed = started.elapsed();

        assert_eq!(
            emitted_chars(&log.snapshot()),
            "привет\n".chars().collect::<Vec<char>>(),
            "replacement must be injected via the replace path"
        );
        assert!(
            elapsed >= Duration::from_millis(40),
            "profiled layout switch delay must apply on the replace path: {elapsed:?}"
        );
        assert!(state.token.is_empty());
    }

    // ---- K1: не заменять, пока пользователь печатает; честный исход инжекции ----

    use super::execute_deferred_replacement;
    use super::run_backend_loop;
    use crate::health::BackendHealth;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Набирает 'ghbdtn' и завершает пробелом при заданном числе непрочитанных
    /// событий за границей (state.pending_events выставляется вызывающим).
    fn type_ghbdtn_and_space_with_pending(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        pending_events: usize,
    ) -> bool {
        type_ghbdtn(app, controller, injector, state);
        state.pending_events = pending_events;
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("space press must be handled")
    }

    #[test]
    fn pending_input_events_postpone_boundary_replacement() {
        // Критерий приёмки K1 (a): за событием-границей стоят непрочитанные
        // события ввода (быстрый набор) — инъекция не выполняется на этом
        // событии: ввод не трогается, граница переадресуется приложению,
        // замена откладывается до тишины.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        let should_forward =
            type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);

        assert!(
            should_forward,
            "boundary keystroke must be forwarded: user input must not be lost"
        );
        assert!(state.token.is_empty());
        assert!(
            state.pending_replacement.is_some(),
            "replacement must be deferred to the next silence, not dropped"
        );
        assert!(
            log.snapshot().is_empty(),
            "no backspace or character may be injected while the user is typing"
        );
    }

    #[test]
    fn deferred_replacement_runs_at_next_silence() {
        // K1 (a): на тишине отложенная с границы замена исполняется с теми же
        // инъекционными механиками и side-эффектами, что и незамедленная.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(log.snapshot().is_empty());

        // Тишина: непрочитанных батчей нет — отложенная замена уходит в ввод.
        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("deferred replacement must not fail");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "deferred replacement must confirm the layout switch before typing"
        );
        // Слово + пробел-граница: 7 backspace, перенабор 'привет '.
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет ".chars().collect::<Vec<char>>()
        );
        assert!(state.pending_replacement.is_none());
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert!(
            state.take_recent_false_positive().is_some(),
            "deferred replacement must feed the false-positive feedback path"
        );
    }

    #[test]
    fn deferred_replacement_cancelled_by_continued_typing() {
        // K1 (a): набор продолжился после границы — курсор сместился,
        // отложенная замена отменяется (иначе backspaces стёрли бы новый текст).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);

        // Пользователь начал следующее слово — нажатие клавиши отменяет
        // отложенную замену.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");
        assert!(
            state.pending_replacement.is_none(),
            "new input must cancel the deferred replacement"
        );
        assert_eq!(state.token, "x");

        // Тишина: исполнять нечего — инъекции нет, ввод не тронут.
        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("deferred executor must be a no-op without a pending replacement");
        assert!(log.snapshot().is_empty());
    }

    #[test]
    fn suppressed_injection_performs_no_side_effects() {
        // Критерий приёмки K1 (b): safe_inject_text вернул Ok(false) — замена
        // не выполнена: ни звука, ни remember_auto_correction, ни обновления
        // active_layout; ничего не инжектируется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.sounds.enabled = true;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        // Прогрев глобального лексикона: первый decide() в процессе лениво
        // грузит словари (~0.5 с) и съел бы suppress-окно (100 мс) до инжекции.
        let mut guard = app.lock();
        guard.process_token("ghbdtn", myswitcher_core::DecisionContext::default());
        drop(guard);

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);

        // Suppress-окно занято «чужой» инъекцией: следующая safe_inject_text
        // внутри replace_last_token вернёт Ok(false).
        let warmed = myswitcher_platform::injection::safe_inject_text(
            &state.suppressor,
            "warmup",
            || Ok(()),
        );
        assert!(warmed.expect("warmup must not fail"));

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("space press must be handled");

        assert!(should_forward);
        assert!(state.token.is_empty());
        assert!(
            log.snapshot().is_empty(),
            "suppressed injection must not emit backspaces or characters: {:?}",
            log.snapshot()
        );
        let guard = app.lock();
        assert_eq!(
            guard.sounds_spawned, 0,
            "suppressed replacement must not play the switch sound"
        );
        // active_layout здесь равен Ru — его выставил process_token на этапе
        // решения (до инжекции); ветка подавленной замены сама active_layout
        // не трогает (ни успешного target_layout, ни отката) — по K1 (b).
        assert!(
            guard.last_error.is_none(),
            "suppression is not a backend failure: last_error must stay clean"
        );
        drop(guard);
        assert!(
            state.take_recent_false_positive().is_none(),
            "suppressed replacement must not remember_auto_correction"
        );
    }

    #[test]
    fn idle_timeout_alone_does_not_touch_last_error_or_recovery() {
        // Критерий приёмки K1 (c): «нездоровье» по одному idle-таймауту
        // (пользователь просто не печатает) — не отказ: last_error не пишется,
        // attempt_recovery не зовётся.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let (_keep_sender, receiver) = std::sync::mpsc::channel();
        let pending_batches = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        // Idle-таймаут 1 мс: бэкенд «нездоров», но порог отказов не достигнут.
        let health = BackendHealth::new(5, 1);
        health.mark_success();
        thread::sleep(Duration::from_millis(5));
        assert!(
            !health.is_healthy(),
            "idle backend must be timeout-unhealthy"
        );
        assert!(!health.failure_threshold_reached());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        run_backend_loop(
            app.clone(),
            receiver,
            pending_batches,
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            true,
        )
        .expect("loop must exit cleanly on stop");

        let guard = app.lock();
        // attempt_recovery в этой ветке вызывается только вместе с записью
        // last_error («Backend was unhealthy, recovery attempted») — чистый
        // last_error означает, что idle-таймаут recovery не запускал.
        assert!(
            guard.last_error.is_none(),
            "idle timeout alone must not set last_error or attempt recovery: {:?}",
            guard.last_error
        );
    }

    #[test]
    fn failure_threshold_still_sets_last_error_and_attempts_recovery() {
        // K1 (c): различение работает и в другую сторону — порог подряд идущих
        // отказов достигнут: recovery зовётся, last_error пишется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let (_keep_sender, receiver) = std::sync::mpsc::channel();
        let pending_batches = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let health = BackendHealth::new(5, 60000);
        for _ in 0..5 {
            health.mark_failure();
        }
        assert!(!health.is_healthy());
        assert!(health.failure_threshold_reached());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector {
            log: EventLog::default(),
        };
        let mut controller = RecordingLayoutController::new(EventLog::default());

        run_backend_loop(
            app.clone(),
            receiver,
            pending_batches,
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            true,
        )
        .expect("loop must exit cleanly on stop");

        // attempt_recovery и запись last_error в этой ветке неразрывны:
        // наличие ошибки подтверждает, что recovery был запущен.
        let guard = app.lock();
        let last_error = guard
            .last_error
            .as_deref()
            .expect("failure threshold reached must attempt recovery and set last_error");
        assert!(
            last_error.contains("recovery"),
            "last_error must describe the recovery attempt: {last_error}"
        );
    }

    // ---- K6: гонки пробела в конце предложения — счётчик press'ов и батч ----

    /// K6 (c)/K11: мок-инжектор, пишущий пачки emit_key_clicks и
    /// emit_keystrokes одним событием журнала — проверка, что
    /// replace_last_token зовёт оба батч-метода ровно один раз
    /// (стирание и перенабор), а не посимвольно.
    struct BatchRecordingInjector {
        log: EventLog,
    }

    impl Injector for BatchRecordingInjector {
        fn emit_key_press(&mut self, key: Key) -> Result<()> {
            self.log.push(RecordedEvent::EmitKeyPress(key.code()));
            Ok(())
        }

        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.log.push(RecordedEvent::EmitKeyRelease(key.code()));
            Ok(())
        }

        fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
            self.log
                .push(RecordedEvent::EmitChar(layout, ch, caps_lock));
            Ok(())
        }

        fn emit_key_clicks(&mut self, key: Key, count: usize) -> Result<()> {
            self.log
                .push(RecordedEvent::EmitKeyClickBatch(key.code(), count));
            Ok(())
        }

        fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
            self.log
                .push(RecordedEvent::EmitKeystrokes(keys.to_vec()));
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "batch-recording"
        }
    }

    /// K6 (b): мок-контроллер, инкрементирующий счётчик press'ов при каждом
    /// опросе current_layout — имитация press'а, пришедшего в verify-окне
    /// между решением и стиранием (вторая проверка replace_last_token).
    struct RaceInjectingController {
        log: EventLog,
        counter: Arc<AtomicU64>,
        current: Layout,
    }

    impl LayoutController for RaceInjectingController {
        fn backend_name(&self) -> &'static str {
            "race-injecting"
        }

        fn current_layout(&self) -> Result<Layout> {
            self.counter.fetch_add(1, Ordering::Release);
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.log.push(RecordedEvent::SwitchTo(layout.clone()));
            self.current = layout;
            Ok(())
        }
    }

    #[test]
    fn event_queue_counts_presses_per_batch() {
        // K6 (a): ридеры инкрементируют счётчик на каждый press-событие
        // батча: нажатия клавиш, автоповторы и клики мыши считаются,
        // отпускания — нет (курсор не двигают, ср. event_moves_cursor).
        let (sender, _receiver) = std::sync::mpsc::channel();
        let queue = EventQueue::new(sender);

        queue.count_presses(&[
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            PlatformInputEvent::KeyRepeat { key: Key::KEY_A },
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        ]);
        assert_eq!(
            queue.physical_press_counter.load(Ordering::Acquire),
            3,
            "press + auto-repeat + mouse press must be counted, releases not"
        );

        // Батч без press'ов счётчик не двигает.
        queue.count_presses(&[PlatformInputEvent::KeyRelease { key: Key::KEY_B }]);
        assert_eq!(queue.physical_press_counter.load(Ordering::Acquire), 3);
    }

    #[test]
    fn replace_last_token_defers_when_presses_arrived_after_decision() {
        // K6 (b), проверка 1: ридер успел забрать новые press'ы после замера
        // решения — инъекция не выполняется вовсе (ни backspace, ни символы,
        // ни даже переключение раскладки), ошибка ReplacementRaced.
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        // Замер на момент решения (до process_token в продуктивном пути)...
        let press_counter_at_decision = counter.load(Ordering::Acquire);
        // ...а затем ридер забрал два новых press'а:
        counter.fetch_add(2, Ordering::Release);

        let result = replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: Some(' '),
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision,
            race_policy: RacePolicy::Defer,
        });

        let error = result.expect_err("raced replacement must be deferred");
        let raced = error
            .downcast_ref::<ReplacementRaced>()
            .expect("deferred replacement must be ReplacementRaced");
        assert_eq!(raced.arrived, 2, "both arrived presses must be reported");
        assert!(
            log.snapshot().is_empty(),
            "raced replacement must not inject anything (no switch, no backspaces, no chars): {:?}",
            log.snapshot()
        );
    }

    #[test]
    fn replace_last_token_defers_when_presses_arrive_during_layout_verify() {
        // K6 (b), проверка 2: press пришёл в verify-окне (verify-петля +
        // пауза активации раскладки открывают второе окно в десятки мс) —
        // backspace-фаза ещё не началась, инъекция отменяется целиком.
        // Задокументированная цена: раскладка уже переключена (свитч без
        // порчи текста; повторится на ближайшей тишине).
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let counter = Arc::new(AtomicU64::new(0));
        let mut controller = RaceInjectingController {
            log: log.clone(),
            counter: counter.clone(),
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let press_counter_at_decision = counter.load(Ordering::Acquire);

        let result = replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: None,
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision,
            race_policy: RacePolicy::Defer,
        });

        let error = result.expect_err("press in the verify window must defer the replacement");
        assert!(
            error.is::<ReplacementRaced>(),
            "must be ReplacementRaced, got: {error}"
        );

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "the layout switch did happen before the second check"
        );
        assert_eq!(
            count_backspace_clicks(&events),
            0,
            "no backspace may be injected once a press arrived in the verify window"
        );
        assert!(
            emitted_chars(&events).is_empty(),
            "no character may be injected once a press arrived in the verify window"
        );
    }

    #[test]
    fn replace_last_token_proceeds_on_race_for_manual_policy() {
        // K12 (b), проверка 1 при manual-политике: press'ы, пришедшие в окне
        // между решением и инъекцией, НЕ откладывают manual-замену
        // (DoubleShift/hotkey — пользователь запросил жест явно, батч-инъекция
        // делает окно гонки микро-) — замена выполняется немедленно, дельта
        // только логируется в debug.
        let log = EventLog::default();
        let mut injector = BatchRecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        let press_counter_at_decision = counter.load(Ordering::Acquire);
        counter.fetch_add(2, Ordering::Release);

        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: Some(' '),
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision,
            race_policy: RacePolicy::Proceed,
        })
        .expect("manual replacement must proceed despite raced presses");

        let events = log.snapshot();
        // Полная инъекция: switch → пачка backspace → пачка перенабора.
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "manual replacement must switch the layout"
        );
        assert_eq!(
            count_backspace_clicks(&events),
            7,
            "manual replacement must erase the raced token"
        );
        assert_eq!(
            emitted_chars(&events),
            "привет ".chars().collect::<Vec<char>>(),
            "manual replacement must retype despite raced presses"
        );
    }

    #[test]
    fn replace_last_token_proceeds_on_race_during_layout_verify_for_manual_policy() {
        // K12 (b), проверка 2 при manual-политике: press в verify-окне тоже
        // не отменяет manual-замену — backspace-фаза выполняется.
        let log = EventLog::default();
        let mut injector = BatchRecordingInjector { log: log.clone() };
        let counter = Arc::new(AtomicU64::new(0));
        let mut controller = RaceInjectingController {
            log: log.clone(),
            counter: counter.clone(),
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let press_counter_at_decision = counter.load(Ordering::Acquire);

        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: None,
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision,
            race_policy: RacePolicy::Proceed,
        })
        .expect("manual replacement must proceed despite a press in the verify window");

        let events = log.snapshot();
        assert_eq!(
            count_backspace_clicks(&events),
            6,
            "manual replacement must erase despite the verify-window press"
        );
        assert_eq!(
            emitted_chars(&events),
            "привет".chars().collect::<Vec<char>>(),
            "manual replacement must retype despite the verify-window press"
        );
    }

    #[test]
    fn replace_last_token_erases_whole_phase_in_one_batch() {
        // K6 (c): фаза стирания — ровно ОДИН вызов emit_key_clicks со всеми
        // backspace'ами (токен + граница, общий префикс пуст → 7 кликов),
        // без посимвольных кликов; пачка после переключения раскладки и до
        // перенабора.
        let log = EventLog::default();
        let mut injector = BatchRecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: Some(' '),
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision: counter.load(Ordering::Acquire),
            race_policy: RacePolicy::Defer,
        })
        .expect("replacement must succeed");

        let events = log.snapshot();
        let batches: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitKeyClickBatch(code, count) => Some((*code, *count)),
                _ => None,
            })
            .collect();
        assert_eq!(
            batches,
            vec![(Key::KEY_BACKSPACE.code(), 7)],
            "the whole erasure phase must be one emit_key_clicks call with all backspaces"
        );

        // Порядок T1.4/K6/K11: переключение раскладки → пачка backspace →
        // пачка перенабора (с K11 тоже один батч-вызов).
        let switch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .expect("replacement must switch layout");
        let batch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::EmitKeyClickBatch(..)))
            .expect("batch must be present");
        let retype_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::EmitKeystrokes(..)))
            .expect("replacement must retype the tail");
        assert!(switch_pos < batch_pos && batch_pos < retype_pos);
        assert_eq!(
            emitted_chars(&events),
            "привет ".chars().collect::<Vec<char>>()
        );
    }

    #[test]
    fn replace_last_token_retypes_in_one_batch_with_exact_keystrokes() {
        // K11: перенабор — ровно ОДИН вызов emit_keystrokes со всеми
        // кейстroke'ами хвоста (включая границу), порядок = порядок символов
        // замены, shift-флаги вычислены по целевой раскладке и caps-факту:
        // «Пр » → [Shift+KEY_G ('П'), KEY_H ('р'), KEY_SPACE].
        let log = EventLog::default();
        let mut injector = BatchRecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));

        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "Gh",
            boundary: Some(' '),
            replacement: "Пр",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: test_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision: counter.load(Ordering::Acquire),
            race_policy: RacePolicy::Defer,
        })
        .expect("replacement must succeed");

        let events = log.snapshot();
        let batches: Vec<&[KeyStroke]> = events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => Some(strokes.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(
            batches.len(),
            1,
            "the whole retype phase must be one emit_keystrokes call, got: {batches:?}"
        );
        let expected: &[KeyStroke] = &[
            KeyStroke {
                key: Key::KEY_G,
                shift: true, // 'П'
            },
            KeyStroke {
                key: Key::KEY_H,
                shift: false, // 'р'
            },
            KeyStroke {
                key: Key::KEY_SPACE,
                shift: false, // граница ' '
            },
        ];
        assert_eq!(
            batches[0],
            expected,
            "exact keystrokes with shift flags, in replacement order"
        );

        // Порядок фаз: переключение раскладки → пачка backspace → батч перенабора.
        let switch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .expect("replacement must switch layout");
        let batch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::EmitKeyClickBatch(..)))
            .expect("erasure batch must be present");
        let retype_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::EmitKeystrokes(..)))
            .expect("retype batch must be present");
        assert!(switch_pos < batch_pos && batch_pos < retype_pos);
        // Общий префикс «Gh»/«Пр » пуст: стираются 'G', 'h' и граница — 3 клика.
        assert_eq!(count_backspace_clicks(&events), 3);
    }

    #[test]
    fn deferred_replacement_postponed_when_presses_race_the_window() {
        // K6 (b): в окне между проверкой тишины и инъекцией отложенной
        // замены ридер забрал новые press'ы (имитация опросом раскладки в
        // RaceInjectingController) — замена возвращается в ожидание, ничего
        // не инжектируется, side-эффектов нет. Штатное исполнение без гонки
        // покрывает deferred_replacement_runs_at_next_silence.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        let initial_log_len = log.snapshot().len();

        // Исполнение на тишине, но опрос раскладки в verify-петле двигает
        // счётчик press'ов — вторая проверка откладывает замену.
        let counter = state.physical_press_counter.clone();
        let mut race_controller = RaceInjectingController {
            log: log.clone(),
            counter,
            current: Layout::EnUs,
        };
        execute_deferred_replacement(
            &app,
            &mut race_controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("deferred executor must swallow the race as a postponement");

        assert!(
            state.pending_replacement.is_some(),
            "raced deferred replacement must stay pending for the next silence tick"
        );
        let events = &log.snapshot()[initial_log_len..];
        assert_eq!(
            count_backspace_clicks(events),
            0,
            "no backspace may be injected in the raced window"
        );
        assert!(
            emitted_chars(events).is_empty(),
            "no character may be injected in the raced window"
        );
        // active_layout здесь равен Ru — его выставил process_token на этапе
        // решения (до инъекции); гонка side-эффектов инъекции не добавляет
        // (ср. suppressed_injection_performs_no_side_effects).
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert!(
            state.take_recent_false_positive().is_none(),
            "raced replacement must not remember_auto_correction"
        );
    }
}
