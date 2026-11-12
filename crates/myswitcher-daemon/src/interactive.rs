use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use evdev::{Device, Key};
use myswitcher_config::{AppConfig, BackendConfig, BackendMode, CaptureMode, EngineTimings};
use myswitcher_core::{
    keyboard::remap_token, Decision, DecisionAction, DecisionContext, FieldKind, Layout,
};
use myswitcher_platform::{
    capture_active_window_context, create_layout_controller, detect_session_type,
    evdev_button_to_platform, is_boundary, ActiveWindowContext, InjectionSuppressor, Injector,
    LayoutController, PlatformInputEvent, SessionType, UinputInjector, X11CaptureConfig,
    X11TestInjector,
};
use parking_lot::Mutex;
use tracing::{debug, error, info, warn};

use crate::app::DaemonApp;
use crate::health::BackendHealth;
use crate::hotkeys::{DoubleShiftDetector, HotkeyAction, SingleShiftDetector, SplitShiftTimings};
use crate::selected_text::prepare_selected_text_conversion;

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

    // 3 failures, 5 second timeout (not 1s to avoid false positives when user is not typing)
    let health = BackendHealth::new(5, 60000);

    {
        let mut guard = app.lock();
        guard.backend_name = backend_name.clone();
        guard.active_layout = current_layout.clone();
        guard.last_error = None;
    }

    let (sender, receiver) = mpsc::channel();
    // The recovery supervisor holds a sender clone, so the channel never fully
    // disconnects and reader threads can be respawned into the running loop.
    let recovery = DeviceRecovery::new(backend_config, stop.clone(), sender.clone());
    for input_device in devices.drain(..) {
        spawn_reader_thread(input_device, sender.clone(), stop.clone(), grab_devices);
    }
    // Passive mouse monitoring: clicks act as word boundaries (Caramba
    // parity). Missing or unreadable mice degrade silently.
    spawn_mouse_readers(sender.clone(), stop.clone());
    drop(sender);

    thread::spawn(move || {
        info!(
            "interactive backend started: {backend_name} (capture: {})",
            if grab_devices { "grab" } else { "passive" }
        );
        let mut state = RuntimeState::with_focus_tracking(current_layout, focus_changed);
        state.passive_capture = !grab_devices;
        let mut injector = injector;
        if let Err(error) = run_backend_loop(
            app.clone(),
            receiver,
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

    let health = BackendHealth::new(5, 60000);

    {
        let mut guard = app.lock();
        guard.backend_name = backend_name.clone();
        guard.active_layout = current_layout.clone();
        guard.last_error = None;
    }

    let raw_receiver =
        myswitcher_platform::spawn_x11_capture_thread(X11CaptureConfig { stop: stop.clone() })
            .context("failed to start X11 RECORD capture thread")?;

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(batch) = raw_receiver.recv() {
            if sender.send(ReaderMessage::Batch(batch)).is_err() {
                break;
            }
        }
    });

    thread::spawn(move || {
        info!("X11 capture backend started: {backend_name} (capture: passive)");
        let mut state = RuntimeState::with_focus_tracking(current_layout, focus_changed);
        // X11 RECORD пассивен по построению: ввод не изымается, системный
        // аккорд Alt+Shift переключает раскладку сам.
        state.passive_capture = true;
        if let Err(error) = run_backend_loop(
            app.clone(),
            receiver,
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
        guard.backend_name = backend_name.clone();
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

// 8 параметров — состояние цикла бэкенда (приложение, приёмник, стоп-флаг,
// контроллер раскладки, инжектор, runtime-состояние, здоровье, восстановление):
// все живут одним жизненным циклом потока, группировка в структуру усложнила
// бы код без пользы.
#[allow(clippy::too_many_arguments)]
fn run_backend_loop<I: Injector>(
    app: Arc<Mutex<DaemonApp>>,
    receiver: mpsc::Receiver<ReaderMessage>,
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
                    if health.attempt_recovery(true) {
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

                for event in events {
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
                if let Err(error) =
                    poll_single_shift_expiry(&app, layout_controller, injector, state, Instant::now())
                {
                    warn!("single-shift expiry handling failed: {error:#}");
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
    if hotkeys.convert_last_word.is_double_shift()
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
        if state.check_double_shift(phase, Instant::now(), &splitshift_timings) {
            info!("DoubleShift detected, triggering last word conversion");
            // Конфликт с одиночным тапом (T3.3) — в пользу двойного: двойной
            // детект видит оба тапа и срабатывает на нажатии второго, ждущий
            // истечения окна одиночный жест отменяется.
            state.cancel_single_shift();
            state.mark_consumed_releases([key]);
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
        sync_layout(layout_controller, &app)?
    } else {
        // T1.6 (c), паритет Caramba: если в середине слова раскладка сменилась
        // внешне (системный свитч мимо демона), слово набрано в двух
        // раскладках — конвертировать его целиком нельзя, токен сбрасывается.
        // Текущая клавиша переадресуется приложению; новое слово начнётся со
        // следующей буквы уже в фактически активной раскладке.
        let current_layout = sync_layout(layout_controller, &app)?;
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

    state.token_layout = token_layout;

    if is_boundary(ch) {
        if state.token.is_empty() {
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

            if let Err(error) = replace_last_token(ReplaceParams {
                injector,
                layout_controller,
                original_token: &token,
                boundary: Some(ch),
                replacement: &replacement,
                target_layout: target_layout.clone(),
                caps_lock: state.modifiers.caps_lock,
                suppressor: &state.suppressor,
                timings,
            }) {
                let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                let mut guard = app.lock();
                guard.last_error = Some(error.to_string());
                guard.active_layout = state.token_layout.clone();
                if verify_exhausted {
                    guard.stats.record_backend_failure();
                }
            } else {
                let mut guard = app.lock();
                guard.active_layout = target_layout.clone();
                guard.last_error = None;
                guard.mark_runtime_dirty();
                // T2.6: звук сопровождает автозамену (spawn detached, ошибки
                // воспроизведения — тихо в last_error).
                guard.play_switch_sound();
                // T3.1: popup-уведомление «ghbdtn → привет (EN→RU)» уходит в
                // сессионную шину из потока-notifier'а (не блокирует ввод;
                // ошибки DBus пропускаются тихо). Хвостовой дефис в тело не
                // входит — уведомляем о паре слово→замена.
                guard.notify_switch(
                    word,
                    decision.replacement.as_deref().unwrap_or(word),
                    &state.token_layout,
                    &target_layout,
                );
                // T5.1: decision перемещается без clone() — клон уносил
                // explanation со всеми кандидатами. remember хранит решение
                // для false-positive фидбека по backspace; порядок с
                // звуком/уведомлением не пересекается по состоянию.
                state.remember_auto_correction(word.to_string(), decision);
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
            // T4.2: контекст активного окна для профиля таймингов. Токена
            // (и state.token_window) при конвертации выделения может не быть,
            // а selection-путь ниже сам захватывает то же окно для решения.
            let window = capture_active_window_context();
            let (result, timings) = {
                let mut guard = app.lock();
                let timings = SwitchTimings::for_window(&guard.config, window.as_ref());
                (prepare_selected_text_conversion(&mut guard), timings)
            };
            match result {
                Ok(Some(conversion)) if conversion.replacement != conversion.original => {
                    if let Err(error) = replace_selected_text(
                        injector,
                        layout_controller,
                        &conversion.replacement,
                        conversion.target_layout,
                        state.modifiers.caps_lock,
                        &state.suppressor,
                        timings,
                    ) {
                        warn!("Failed to inject selected text replacement: {}", error);
                        let verify_exhausted =
                            error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                        let mut guard = app.lock();
                        guard.last_error =
                            Some(format!("Selected text injection failed: {}", error));
                        if verify_exhausted {
                            guard.stats.record_backend_failure();
                        }
                    }
                }
                Ok(Some(_)) | Ok(None) => {}
                Err(error) => {
                    warn!("Failed to convert selected text: {}", error);
                    let mut guard = app.lock();
                    guard.last_error = Some(format!("Selected text conversion failed: {}", error));
                }
            }
            Ok(())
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
            let mut guard = app.lock();
            guard.switch_layout_state(next_layout.clone());
            guard.last_error = None;
            state.clear_token();
            info!("layout switched via hotkey to {}", next_layout.as_code());
            Ok(())
        }
    }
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

    let mut guard = app.lock();
    let context = state.decision_context(token_layout, true);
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
                    caps_lock: state.modifiers.caps_lock,
                    suppressor: &state.suppressor,
                    timings,
                }) {
                    warn!("Failed to inject replacement: {}", error);
                    let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                    let mut guard = app.lock();
                    guard.last_error = Some(format!("Injection failed: {}", error));
                    if verify_exhausted {
                        guard.stats.record_backend_failure();
                    }
                } else {
                    let mut guard = app.lock();
                    guard.observe_manual_correction(
                        &result.original,
                        &result.replacement,
                        result.target_layout.clone(),
                        &result.decision,
                    );
                    guard.last_error = None;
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
    let replacement = format!("{}{}", remap_token(word, target_layout.clone()), hyphen_suffix);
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
        caps_lock: state.modifiers.caps_lock,
        suppressor: &state.suppressor,
        timings,
    }) {
        warn!("Failed to inject singleshift replacement: {}", error);
        let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
        let mut guard = app.lock();
        guard.last_error = Some(format!("Singleshift injection failed: {}", error));
        if verify_exhausted {
            guard.stats.record_backend_failure();
        }
    } else {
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
}

/// Шаг verify-поллинга `current_layout` после `switch_to` (мс).
const LAYOUT_VERIFY_POLL_MS: u64 = 10;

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

/// Смена раскладки с подтверждением и ретраями (T1.4, parity Caramba #20):
/// после `switch_to` опрашивать `current_layout` с шагом 10 мс до дедлайна
/// `verify_timeout`; если целевая раскладка не подтвердилась — повторять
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

/// Опрашивает `current_layout` с шагом 10 мс до дедлайна `timeout`.
/// `None` — целевая раскладка подтверждена; `Some` — описание последнего
/// расхождения (ошибка чтения раскладки трактуется как «ещё не сменилась»).
fn poll_layout_until(
    layout_controller: &dyn LayoutController,
    target: &Layout,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let mismatch = match layout_controller.current_layout() {
            Ok(current) if current == *target => return None,
            Ok(current) => format!("active layout is {}", current.as_code()),
            Err(error) => format!("layout read failed: {error:#}"),
        };
        if Instant::now() >= deadline {
            return Some(mismatch);
        }
        thread::sleep(Duration::from_millis(LAYOUT_VERIFY_POLL_MS));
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

    // Используем safe_inject_text для атомарной проверки и mark
    myswitcher_platform::injection::safe_inject_text(suppressor, &retype, || {
        // 1. Включить целевую раскладку и дождаться её фактического
        //    подтверждения (verify-поллинг + ретраи, T1.4): перенабор в старой
        //    раскладке недопустим.
        switch_layout_verified(layout_controller, &target_layout, &timings)?;
        thread::sleep(timings.layout_activation_to_backspaces);

        // 2. Backspace до общего префикса старого и нового текста
        for _ in 0..backspace_count {
            injector.emit_key_click(Key::KEY_BACKSPACE)?;
        }
        thread::sleep(timings.backspaces_to_retyping);

        // 3. Инъекция хвоста замены (включая границу, если она не вошла в префикс)
        for ch in retype.chars() {
            injector.emit_char(target_layout.clone(), ch, caps_lock)?;
            suppressor.increment_injected();
            thread::sleep(timings.per_char_delay);
        }

        Ok(())
    })?;

    Ok(())
}

fn replace_selected_text(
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
    myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
        // Подтверждённое переключение раскладки до любого ввода (T1.4):
        // текст инжектируется только в фактически активной целевой раскладке.
        switch_layout_verified(layout_controller, &target_layout, &timings)?;
        thread::sleep(timings.layout_activation_to_backspaces);

        for ch in replacement.chars() {
            injector.emit_char(target_layout.clone(), ch, caps_lock)?;
            suppressor.increment_injected();
            thread::sleep(timings.per_char_delay);
        }

        Ok(())
    })?;

    Ok(())
}

fn sync_layout(
    layout_controller: &mut dyn LayoutController,
    app: &Arc<Mutex<DaemonApp>>,
) -> Result<Layout> {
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
fn spawn_mouse_readers(sender: mpsc::Sender<ReaderMessage>, stop: Arc<AtomicBool>) {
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
        spawn_mouse_reader_thread(input_device, sender.clone(), stop.clone());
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
fn spawn_mouse_reader_thread(
    input_device: InputDevice,
    sender: mpsc::Sender<ReaderMessage>,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        // No grab() here on purpose: the mouse is neither captured nor
        // replayed, only observed for clicks.
        run_mouse_reader_loop(input_device, &sender, &stop);
    });
}

/// Read events from a mouse device (passively, without grab) until the stop
/// flag is set or reading fails. Only button clicks are forwarded; motion,
/// wheel and side buttons are dropped. A dying mouse must never take the
/// backend down, so errors are logged and the thread exits quietly.
fn run_mouse_reader_loop(
    mut input_device: InputDevice,
    sender: &mpsc::Sender<ReaderMessage>,
    stop: &AtomicBool,
) {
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

                if sender.send(ReaderMessage::Batch(batch)).is_err() {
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
    sender: mpsc::Sender<ReaderMessage>,
    stop: Arc<AtomicBool>,
    grab: bool,
) {
    thread::spawn(move || {
        let mut input_device = input_device;
        if grab {
            // Try to grab the device
            if let Err(error) = input_device.device.grab() {
                let _ = sender.send(ReaderMessage::Error(format!(
                    "failed to grab {} ({}): {error}",
                    input_device.name, input_device.path
                )));
                return;
            }

            // Mark as grabbed - Drop will ungrab on any exit (including panic)
            input_device.grabbed = true;
        }

        run_reader_loop(input_device, &sender, &stop);
    });
}

/// Spawn a reader thread for a device already grabbed by
/// [`DeviceRecovery::respawn_readers`]. On exit the path is released from the
/// claimed set so a later recovery can re-grab the device.
fn spawn_respawned_reader(
    input_device: InputDevice,
    claimed: Arc<Mutex<HashSet<String>>>,
    sender: mpsc::Sender<ReaderMessage>,
    stop: Arc<AtomicBool>,
) {
    let path = input_device.path.clone();
    thread::spawn(move || {
        run_reader_loop(input_device, &sender, &stop);
        claimed.lock().remove(&path);
    });
}

/// Read events from a device until the stop flag is set or reading fails.
/// In grab mode (`input_device.grabbed`) dropping `input_device` ungrabs the
/// device on any exit; in passive mode the device is only observed.
fn run_reader_loop(
    mut input_device: InputDevice,
    sender: &mpsc::Sender<ReaderMessage>,
    stop: &AtomicBool,
) {
    info!(
        "{} keyboard device: {} ({})",
        if input_device.grabbed { "grabbed" } else { "monitoring (passive)" },
        input_device.name, input_device.path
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

                if sender.send(ReaderMessage::Batch(batch)).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = sender.send(ReaderMessage::Error(format!(
                    "failed to read {} ({}): {error}",
                    input_device.name, input_device.path
                )));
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
    sender: mpsc::Sender<ReaderMessage>,
    /// Device paths currently held by respawned reader threads; devices in
    /// this set still have a live reader and are skipped by re-enumeration.
    claimed: Arc<Mutex<HashSet<String>>>,
}

impl DeviceRecovery {
    fn new(
        config: BackendConfig,
        stop: Arc<AtomicBool>,
        sender: mpsc::Sender<ReaderMessage>,
    ) -> Self {
        Self {
            config,
            stop,
            sender,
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
            spawn_respawned_reader(input_device, claimed, self.sender.clone(), self.stop.clone());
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
}

impl RuntimeState {
    /// Тестовый конструктор: без связи с наблюдателем фокуса (T4.1).
    #[cfg(test)]
    fn new(initial_layout: Layout) -> Self {
        Self::with_focus_tracking(initial_layout, Arc::new(AtomicBool::new(false)))
    }

    /// T4.1: состояние, связанное с потоком-наблюдателем фокуса общим
    /// флагом (`spawn_focus_watcher`).
    fn with_focus_tracking(initial_layout: Layout, focus_changed: Arc<AtomicBool>) -> Self {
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
        }
    }

    fn clear_token(&mut self) {
        self.token.clear();
        self.token_window = None;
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
    use super::evdev_degraded_mode;
    use super::replace_last_token;
    use super::replace_selected_text;
    use super::split_trailing_hyphen;
    use super::{
        consume_focus_change, handle_event, poll_single_shift_expiry, KeyPhase, RecoveryBackoff,
        ReplaceParams, RuntimeState, SwitchTimings,
    };
    use crate::hotkeys::SplitShiftTimings;
    use crate::app::DaemonApp;
    use crate::stats::DaemonStats;
    use anyhow::Result;
    use evdev::Key;
    use myswitcher_config::{AppConfig, AppPaths, AppProfile, BackendConfig, BackendMode, HotkeyTimings};
    use myswitcher_core::Layout;
    use myswitcher_platform::{
        InjectionSuppressor, Injector, LayoutController, MouseButton, PlatformInputEvent,
        SessionType,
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
            self.log.push(RecordedEvent::EmitChar(layout, ch, caps_lock));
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
        })
        .expect("replace_last_token should succeed for emittable text");
        log.snapshot()
    }

    /// Количество кликов backspace (нажатий KEY_BACKSPACE) в журнале.
    fn count_backspace_clicks(events: &[RecordedEvent]) -> usize {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_BACKSPACE.code()
                )
            })
            .count()
    }

    /// Символы, введённые через emit_char, в порядке инъекции.
    fn emitted_chars(events: &[RecordedEvent]) -> Vec<char> {
        events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitChar(_, ch, _) => Some(*ch),
                _ => None,
            })
            .collect()
    }

    /// Фаза стирания: события между переключением раскладки и первым
    /// введённым символом (порядок T1.4: switch(+verify) → backspaces → ввод).
    fn erasure_phase(events: &[RecordedEvent]) -> &[RecordedEvent] {
        let switch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .expect("replacement must switch layout before erasing");
        let first_char_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::EmitChar(..)))
            .unwrap_or(events.len());
        &events[switch_pos + 1..first_char_pos]
    }

    #[test]
    fn replace_selected_text_emits_each_char_once_after_layout_switch() {
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();

        replace_selected_text(
            &mut injector,
            &mut controller,
            "привет",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
        )
        .expect("injection of emittable text should succeed");

        let events = log.snapshot();
        // Первое действие — переключение раскладки, до любого символа.
        assert_eq!(events[0], RecordedEvent::SwitchTo(Layout::Ru));
        // Каждый символ введён ровно один раз, в исходном порядке и целевой раскладкой.
        let expected: Vec<RecordedEvent> = "привет"
            .chars()
            .map(|ch| RecordedEvent::EmitChar(Layout::Ru, ch, false))
            .collect();
        assert_eq!(events[1..], expected);
    }

    #[test]
    fn replace_selected_text_bails_before_injection_on_unsupported_char() {
        let log = EventLog::default();
        let mut injector = RecordingInjector { log: log.clone() };
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "пπт", // 'π' отсутствует в KEYMAP
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
        );

        // Ошибка — и ни одна часть текста не введена, ни переключения не было.
        assert!(result.is_err());
        assert!(log.snapshot().is_empty());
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
        assert!(!events.is_empty(), "Enter must trigger replacement injection");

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

        // Затем инъекция: сначала слово, '\n' — последним символом.
        let injected: Vec<char> = events
            .iter()
            .filter_map(|event| match event {
                RecordedEvent::EmitChar(_, ch, _) => Some(*ch),
                _ => None,
            })
            .collect();
        assert_eq!(injected, "привет\n".chars().collect::<Vec<char>>());
        for event in &events {
            if let RecordedEvent::EmitChar(layout, _, _) = event {
                assert_eq!(layout, &Layout::Ru, "word must be retyped in target layout");
            }
        }

        assert!(state.token.is_empty());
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

        shift_tap(&app, &mut controller, &mut injector, &mut state, Duration::from_millis(2));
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

        // Внешний системный свитч: демон узнаёт о нём только через
        // current_layout (sync_layout), буфер токена не сбрасывается сам.
        controller.current = Layout::Ru;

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

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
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

        shift_tap(&app, &mut controller, &mut injector, &mut state, Duration::from_millis(2));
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

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(&app, &mut controller, &mut injector, &mut state, Duration::from_millis(2));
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

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(&app, &mut controller, &mut injector, &mut state, Duration::from_millis(2));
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

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }

        shift_tap(&app, &mut controller, &mut injector, &mut state, Duration::from_millis(2));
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

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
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
            handle_event(app.clone(), &mut controller, &mut injector, &mut state, event)
                .expect("handle_event failed");
        }

        assert!(
            log.snapshot().is_empty(),
            "a key between taps must cancel the double shift"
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
        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D, Key::KEY_T, Key::KEY_N] {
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
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
            .expect("expiry poll must not fail");

        let events = log.snapshot();
        assert_eq!(count_layout_switches(&events), 1, "single tap must convert once");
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
        assert_eq!(state.token, "ч", "the letter after expiry must start a new token");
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
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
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
        assert_eq!(count_layout_switches(&events), 1, "double shift must convert once");
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert!(state.token.is_empty());

        // После истечения окна одиночного тапа повторной конвертации нет.
        thread::sleep(Duration::from_millis(30));
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
            .expect("expiry poll must not fail");
        assert_eq!(
            count_layout_switches(&log.snapshot()),
            1,
            "the pending single tap must be cancelled by the double shift"
        );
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
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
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
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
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
        poll_single_shift_expiry(&app, &mut controller, &mut injector, &mut state, Instant::now())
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
        let mut state = RuntimeState::with_focus_tracking(Layout::EnUs, flag);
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
        consume_focus_change(&app, &mut controller, &mut state).expect("consume_focus_change failed");

        assert!(state.token.is_empty(), "token must be reset on focus change");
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

        consume_focus_change(&app, &mut controller, &mut state).expect("consume_focus_change failed");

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
        consume_focus_change(&app, &mut controller, &mut state).expect("consume_focus_change failed");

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
        consume_focus_change(&app, &mut controller, &mut state).expect("consume_focus_change failed");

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
        let mut state = RuntimeState::with_focus_tracking(Layout::EnUs, flag.clone());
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
        let timings = SwitchTimings::for_window(&config, Some(&window_context(Some("kitty"), None)));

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
        for window in [None, Some(window_context(Some("Alacritty"), Some("alacritty")))] {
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

        let timings = SwitchTimings::for_window(&config, Some(&window_context(Some("kitty"), None)));
        assert_eq!(timings.per_char_delay, Duration::from_millis(11));
        assert_eq!(
            timings.layout_activation_to_backspaces,
            Duration::from_millis(12)
        );
    }

    #[test]
    fn app_profile_slows_injection_on_the_replace_path() {
        // E2E по нижней границе: профиль kitty замедляет посимвольную
        // инъекцию автозамены. thread::sleep спит не меньше заданного, поэтому
        // 7 символов замены ("привет\n") × 20 мс дают гарантированные 140 мс.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(profile_config("kitty", 20, 0), temp.path());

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
            elapsed >= Duration::from_millis(140),
            "profiled injection delay must slow the retyping: {elapsed:?}"
        );
        assert!(state.token.is_empty());
    }
}
