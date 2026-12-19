use std::{
    collections::HashMap,
    io,
    os::unix::io::AsRawFd,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use evdev::{Device, Key};
use myswitcher_config::{BackendConfig, BackendMode, CaptureMode, FeaturesConfig};
use myswitcher_core::{
    keyboard::{peel_trailing_glued_punct_for_force, remap_token},
    Decision, DecisionAction, DecisionContext, DecisionReason, FieldKind, Layout,
};
use myswitcher_platform::{
    capture_active_window_context, create_layout_controller, detect_session_type,
    get_clipboard_backend, is_boundary_key, ActiveWindowContext, ClipboardBackend,
    ClipboardResult, InjectionSuppressor, Injector, LayoutController, MouseButton,
    MouseDragTracker, PlatformInputEvent, SessionType, SharedMouseButtons, UinputInjector,
    X11CaptureConfig, X11TestInjector, DEFAULT_SELECTION_TIMEOUT_MS,
};
use parking_lot::Mutex;
use tracing::{debug, error, info, warn};

use crate::app::{DaemonApp, ReplacementOutcome};
use crate::health::BackendHealth;
use crate::hotkeys::{
    DoubleShiftDetector, HotkeyAction, HotkeyBindings, ShiftSide, SingleShiftDetector,
    SplitShiftTimings,
};
use crate::midword;
use crate::selected_text;
use crate::layout_sync::{sync_layout, LayoutError, LayoutPollMode, LAYOUT_CACHE_TTL};
use crate::replacement::{
    replace_last_token, replace_last_token_with_context,
    replace_last_token_with_forwarded_held_key, replace_selected_text_with_strategy,
    switch_layout_verified, HeldKeysTimeout, InjectionSuppressed, LayoutVerifyExhausted,
    RacePolicy, ReplacementContext, ReplacementRaced, ReplaceParams, SwitchTimings,
};
use crate::watchdog::{self, GrabRegistry, GRAB_STALL_TIMEOUT, WATCHDOG_POLL_INTERVAL};
#[cfg(test)]
use crate::replacement::verify_poll_delay;

/// Классификация результата инъекции в [`ReplacementOutcome`] по тем же
/// маркерным типам ошибок, что различал прежний код (InjectionSuppressed /
/// ReplacementRaced / HeldKeysTimeout / прочие): Ok → Applied, подавление →
/// Suppressed, гонка → Raced, зажатые физические клавиши (L3) → Deferred
/// (замена вернётся в pending_replacement), любой иной сбой → Failed.
fn outcome_from_replace_result(result: &Result<()>) -> ReplacementOutcome {
    match result {
        Ok(()) => ReplacementOutcome::Applied,
        Err(error) if error.is::<InjectionSuppressed>() => ReplacementOutcome::Suppressed,
        Err(error) if error.is::<ReplacementRaced>() => ReplacementOutcome::Raced,
        Err(error) if error.is::<HeldKeysTimeout>() => ReplacementOutcome::Deferred,
        Err(_) => ReplacementOutcome::Failed,
    }
}

/// Видимая (не тихая) фиксация отказа опроса раскладки: префикс
/// `layout:` в last_error. Кэш и active_layout при этом не трогаются —
/// политику (abort/keep-token/clear-token) выбирает место вызова.
/// M18: resync-исключение из Applied-only правила — общая точка для всех
/// Failed-arm точек входа. После сорвавшейся замены switch_to мог
/// приземлиться (verify-опросы исчерпались на ошибках чтения), а кэш и
/// active_layout остались старыми до следующего опроса. Force-переполлинг
/// ставит только подтверждённую раскладку (sync_layout при ошибке кэш и
/// active_layout не трогает); снимки токена не пишутся.
fn resync_layout_after_failed_injection(
    state: &mut RuntimeState,
    layout_controller: &mut dyn LayoutController,
    app: &Arc<Mutex<DaemonApp>>,
    context: &str,
) {
    if let Err(resync_error) = sync_layout(state, layout_controller, app, LayoutPollMode::Force) {
        warn!("layout resync after failed {context} replacement failed: {resync_error}");
    }
}

fn note_layout_error(app: &Arc<Mutex<DaemonApp>>, error: &LayoutError) {
    warn!("{error}");
    app.lock().last_error = Some(format!("layout: {error}"));
}

/// X4: захват ввода без реального переключения раскладки запрещён —
/// noop-контроллер только flips внутреннее поле, поэтому «исправление»
/// стёрло бы слово бэкспейсами и напечатало другой регистр/раскладку
/// в ТОЙ ЖЕ реальной раскладке, посчитавшись Applied.
const CAPTURE_REFUSAL_PHRASE: &str = "refusing to capture input";

fn refuse_capture_without_layout_control(backend_name: &str) -> Result<(), String> {
    if backend_name == "noop" || backend_name.ends_with("/noop") {
        Err(format!(
            "layout control unavailable in this environment (layout controller is noop): {CAPTURE_REFUSAL_PHRASE}; start the daemon inside the graphical session (WAYLAND_DISPLAY or DISPLAY must be set)"
        ))
    } else {
        Ok(())
    }
}

/// Сообщение отказа захвата (noop-контроллер) — маркер для
/// fallback-решений ниже и для сохранения причины в `last_error`.
fn is_capture_refusal(message: &str) -> bool {
    message.contains(CAPTURE_REFUSAL_PHRASE)
}

/// Review F2: фоновый опрос layout-only бэкенда не затирает отказ захвата:
/// `last_error` сбрасывается только если его выставил сам опрос
/// (`set_by_layout_poll`), либо он не является отказом захвата X4.
fn should_clear_last_error(current: Option<&str>, set_by_layout_poll: bool) -> bool {
    set_by_layout_poll || !matches!(current, Some(message) if is_capture_refusal(message))
}

pub fn spawn_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    match preferred_mode {
        BackendMode::Evdev => {
            let stop_for_evdev = stop.clone();
            spawn_evdev_backend_thread(app.clone(), preferred_mode, stop_for_evdev).or_else(
                |error| {
                    let backend_config = { app.lock().config.backend.clone() };
                    let session = detect_session_type();
                    // Review F1: отказ X4 случается ровно там, где
                    // evdev_degraded_mode возвращает None (Headless или
                    // выключенный бэкенд сессии) — без особого случая ошибка
                    // уходила бы наверх и layout-only поток не стартовал.
                    let refusal = is_capture_refusal(&format!("{error:#}"));
                    let Some(fallback_mode) =
                        evdev_fallback_mode(&backend_config, session, refusal)
                    else {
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

/// F2: общая настройка capture-бэкендов (evdev и X11 RECORD) — клон
/// конфигурации, пред-проверка устройств (`discover`), контроллер
/// раскладки с отказом X4 на noop, стартовая раскладка/ошибка, инжектор
/// (`create_injector`), наблюдатель фокуса, `BackendHealth`,
/// `set_backend`/`last_error` и канал очереди событий. Ошибка
/// пред-проверки не трогает `last_error` и не запускает наблюдатель.
struct CaptureBackendSetup {
    backend_config: BackendConfig,
    layout_controller: Box<dyn LayoutController>,
    backend_name: String,
    current_layout: Layout,
    focus_changed: Arc<AtomicBool>,
    health: BackendHealth,
    queue: EventQueue,
    receiver: mpsc::Receiver<ReaderMessage>,
    pending_batches: Arc<AtomicUsize>,
    press_counter: Arc<AtomicU64>,
    held_keys: Arc<HeldKeys>,
}

fn prepare_capture_backend<D, I>(
    app: &Arc<Mutex<DaemonApp>>,
    mode: BackendMode,
    name_prefix: &str,
    stop: &Arc<AtomicBool>,
    discover: impl FnOnce(&BackendConfig) -> Result<D>,
    create_injector: impl FnOnce(&D) -> Result<I>,
) -> Result<(CaptureBackendSetup, D, I)> {
    let backend_config = { app.lock().config.backend.clone() };
    let extra = discover(&backend_config)?;
    let layout_controller = create_layout_controller(mode, Some(&backend_config));
    let backend_name = format!("{name_prefix}/{}", layout_controller.backend_name());
    // X4: noop-контроллер (вне графической сессии) — захват запрещён до
    // создания инжектора и запуска ридеров; вызывающий уйдёт в degraded.
    if let Err(message) = refuse_capture_without_layout_control(&backend_name) {
        app.lock().last_error = Some(message.clone());
        error!("{message}");
        bail!("{message}");
    }
    let (current_layout, initial_layout_error) = match layout_controller.current_layout() {
        Ok(layout) => (layout, None),
        Err(error) => (
            app.lock().active_layout.clone(),
            Some(LayoutError::new(&backend_name, &error)),
        ),
    };
    let injector = create_injector(&extra)?;

    // T4.1: наблюдатель смены активного окна (X11) — сброс токена по фокусу
    // и опционально switch_to_en_on_focus.
    let focus_changed = Arc::new(AtomicBool::new(false));
    spawn_focus_watcher(focus_changed.clone(), stop.clone());

    // 5 failures threshold, 60 s idle timeout (a short idle window would flag
    // false positives when the user is simply not typing)
    let health = BackendHealth::new(5, 60000);

    {
        let mut guard = app.lock();
        guard.set_backend(backend_name.clone(), mode);
        match &initial_layout_error {
            // Неподтверждённая раскладка не пишется в active_layout;
            // ошибка видна в last_error, ввод не гейтится.
            Some(error) => guard.last_error = Some(format!("layout: {error}")),
            None => {
                guard.active_layout = current_layout.clone();
                guard.last_error = None;
            }
        }
    }

    let (sender, receiver) = mpsc::channel();
    let queue = EventQueue::new(sender);
    let pending_batches = queue.pending_batches.clone();
    // K6 (a): тот же счётчик press'ов, что инкрементируют ридеры, уходит в
    // RuntimeState бэкенд-цикла (замеры до решения и перед инъекцией).
    let press_counter = queue.physical_press_counter.clone();
    // L3: общий с ридерами трекер физически зажатых клавиш для ожидания
    // отпускания перед инъекцией в passive-режиме.
    let held_keys = queue.held_keys.clone();
    // Wave A3: metadata-only watcher primary selection (Wayland
    // ext-data-control). Сообщения несут только `present: bool`; текст
    // primary читается существующим wl-paste только по DoubleShift. Если
    // протокол недоступен, watcher не стартует — остаётся прежний
    // gesture-гейт свежести выделения.
    if detect_session_type() == SessionType::Wayland {
        let queue_for_primary = queue.clone();
        if myswitcher_platform::spawn_wayland_primary_watcher(
            stop.clone(),
            move |present, initial| {
                queue_for_primary.send_primary_selection_changed(present, initial);
            },
        ) {
            info!("Wayland primary selection watcher spawned");
        }
    }

    Ok((
        CaptureBackendSetup {
            backend_config,
            layout_controller,
            backend_name,
            current_layout,
            focus_changed,
            health,
            queue,
            receiver,
            pending_batches,
            press_counter,
            held_keys,
        },
        extra,
        injector,
    ))
}

fn spawn_evdev_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    let (setup, (mut devices, mut grab_devices), mut injector) = prepare_capture_backend(
        &app,
        preferred_mode,
        "evdev",
        &stop,
        |backend_config| {
            // Passive capture (по умолчанию): клавиатуры не изымаются
            // (EVIOCGRAB), события доходят до системы сами — демон
            // наблюдает и инжектирует исправления через uinput. Отказ
            // демона не может остановить ввод (модель пассивного хука
            // Caramba).
            let grab_devices = backend_config.capture_mode == CaptureMode::Grab;
            let devices = discover_keyboard_devices(backend_config)?;
            if devices.is_empty() {
                bail!(
                    "no keyboard input devices were found; check /dev/input permissions or backend.monitored_devices"
                );
            }
            Ok((devices, grab_devices))
        },
        |(devices, _)| {
            let device_refs: Vec<&Device> = devices.iter().map(|d| &d.device).collect();
            UinputInjector::from_devices(&device_refs)
        },
    )?;
    let CaptureBackendSetup {
        backend_config,
        mut layout_controller,
        backend_name,
        current_layout,
        focus_changed,
        health,
        queue,
        receiver,
        pending_batches,
        press_counter,
        held_keys,
    } = setup;
    // T5a: реестр захваченных fd для dead-man watchdog'а (heartbeat ↔
    // force-ungrab всех grabbed-устройств при зависании цикла).
    let grab_registry = Arc::new(GrabRegistry::new());
    // T5a: стартовый grab preflight — all-or-nothing. Частичный захват
    // (часть клавиатур grabbed, часть passive) давал бы дублирование ввода:
    // при ошибке отпускаем уже взятые устройства и стартуем полностью
    // пассивно, чтобы система сохранила клавиатуру.
    if grab_devices {
        let device_count = devices.len();
        match preflight_grab_all(&mut devices[..], device_count) {
            Ok(()) => {
                for device in &mut devices {
                    device.grabbed = true;
                }
            }
            Err((index, error)) => {
                let failed = &devices[index];
                warn!(
                    "evdev grab preflight failed for {} ({}): {error}; falling back to passive capture",
                    failed.name, failed.path
                );
                grab_registry.request_passive();
                grab_devices = false;
            }
        }
    }
    // T5a: pre-register grabbed fds СРАЗУ после успешного preflight (до
    // спавна watchdog-супервизора и до discover_mouse_devices): иначе
    // супервизор, взведённый до регистрации/старта heartbeat, мог сработать
    // на пустом реестре, выйти и оставить реальные grab'ы без dead-man
    // защиты. Guard переезжает в ридер и снимает fd-регистрацию до закрытия
    // устройства.
    let mut startup_guards: Vec<Option<GrabFdGuard>> = Vec::with_capacity(devices.len());
    if grab_devices {
        for device in &devices {
            let fd = device.device.as_raw_fd();
            grab_registry.register_fd(fd);
            startup_guards.push(Some(GrabFdGuard {
                registry: Arc::clone(&grab_registry),
                fd,
            }));
        }
    } else {
        startup_guards.resize_with(devices.len(), || None);
    }
    // The recovery supervisor holds an EventQueue clone (a live sender), so
    // the channel never fully disconnects and reader threads can be respawned
    // into the running loop.
    // единый реестр живых ридеров — начальные и респавнутые;
    // recovery не стартует второй ридер на клавиатуру с живым первым.
    let live_readers = LiveReaderRegistry::new();
    // Q5: пассивные мышиные ридеры — в собственном LiveReaderRegistry: у
    // combo-устройства (клавиатура с кнопками мыши) один путь, и общий
    // реестр считал бы мёртвый мышиный ридер живым, пока жив клавиатурный.
    let live_mouse_readers = LiveReaderRegistry::new();
    let shared_mouse_buttons = SharedMouseButtons::new();
    let recovery = DeviceRecovery::new(
        backend_config,
        stop.clone(),
        queue.clone(),
        live_readers.clone(),
        live_mouse_readers.clone(),
        shared_mouse_buttons.clone(),
        Arc::clone(&grab_registry),
    );
    // L4a: стартовая диагностика — одна строка со всеми наблюдаемыми
    // устройствами (путь + имя + вид), чтобы проблемы прав/переподключения
    // были видны в логе сразу.
    let mouse_devices = discover_mouse_devices();
    info!(
        "monitored input devices: {}",
        format_monitored_devices(&devices, &mouse_devices)
    );
    for (input_device, startup_guard) in devices.drain(..).zip(startup_guards) {
        spawn_reader_thread(
            input_device,
            queue.clone(),
            stop.clone(),
            grab_devices,
            &live_readers,
            &grab_registry,
            startup_guard,
        );
    }
    // Passive mouse monitoring: clicks act as word boundaries (Caramba
    // parity). Missing or unreadable mice degrade silently.
    spawn_mouse_readers(
        mouse_devices,
        queue.clone(),
        stop.clone(),
        &live_mouse_readers,
        shared_mouse_buttons,
    );
    drop(queue);

    Ok(thread::spawn(move || {
        info!(
            "interactive backend started: {backend_name} (capture: {})",
            if grab_devices { "grab" } else { "passive" }
        );
        let mut state = RuntimeState::with_focus_tracking(
            current_layout,
            focus_changed,
            press_counter,
            held_keys,
        );
        state.passive_capture = !grab_devices;
        // T5a: supervisor стартует только когда ридеры уже зарегистрировали
        // grabbed fd, а backend-поток жив и тикает heartbeat (первый тик до
        // спавна supervisor'а). В passive-fallback (preflight ошибся) grabs
        // отсутствуют — supervisor не нужен.
        if grab_devices {
            let heartbeat = watchdog::global_heartbeat();
            watchdog::bump_heartbeat(&heartbeat);
            if let Err(error) = watchdog::spawn_grab_supervisor(
                heartbeat,
                Arc::clone(&stop),
                Arc::clone(&grab_registry),
                GRAB_STALL_TIMEOUT,
                WATCHDOG_POLL_INTERVAL,
            ) {
                warn!("failed to spawn grab watchdog supervisor: {error}");
            }
        }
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
            Some(&grab_registry),
            !grab_devices,
        ) {
            error!("interactive backend failed: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
        }
    }))
}

fn spawn_x11_capture_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    // Один suppressor на инжектор, RECORD-захват и бэкенд-цикл: событие,
    // порождённое собственной XTest-инъекцией, не переобрабатывается как
    // пользовательский ввод.
    let suppressor = InjectionSuppressor::new();
    let (setup, _, mut injector) = prepare_capture_backend(
        &app,
        BackendMode::X11Capture,
        "x11-capture",
        &stop,
        |_| Ok(()),
        |_| {
            X11TestInjector::new(suppressor.clone())
                .context("failed to create X11 XTest injector")
        },
    )?;
    let CaptureBackendSetup {
        mut layout_controller,
        backend_name,
        current_layout,
        focus_changed,
        health,
        queue,
        receiver,
        pending_batches,
        press_counter,
        held_keys,
        ..
    } = setup;

    let raw_receiver = myswitcher_platform::spawn_x11_capture_thread(X11CaptureConfig {
        stop: stop.clone(),
        suppressor: suppressor.clone(),
    })
    .context("failed to start X11 RECORD capture thread")?;

    thread::spawn(move || {
        while let Ok(batch) = raw_receiver.recv() {
            // K6 (a) + M4: как evdev-ридеры — pending-резерв до подсчёта
            // press'ов (инвариант «посчитанный press имеет видимый батч»).
            // L3: held_keys обновляется ПОСЛЕ подсчёта press'ов, но до
            // отправки батча: обработчик увидит release без ожидания очереди,
            // но не сможет проскочить race-гейт до подсчёта press'ов из того
            // же батча.
            queue.reserve_batch();
            queue.count_presses(&batch);
            queue.update_held_keys(&batch);
            if !queue.send_reserved_batch(batch) {
                break;
            }
        }
    });

    Ok(thread::spawn(move || {
        info!("X11 capture backend started: {backend_name} (capture: passive)");
        let mut state = RuntimeState::with_focus_tracking(
            current_layout,
            focus_changed,
            press_counter,
            held_keys,
        );
        // Тот же suppressor, что у инжектора и захвата: safe_inject_text
        // открывает окно подавления, инжектор помечает собственные события.
        state.suppressor = suppressor;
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
            None,
            true,
        ) {
            error!("X11 capture backend failed: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
        }
    }))
}

/// T4.1: поток-наблюдатель смены активного окна. Событие приходит из
/// крейта platform (X11 PropertyNotify `_NET_ACTIVE_WINDOW`) и только
/// выставляет общий флаг; потребление — в интерактивном бэкенд-цикле
/// (`consume_focus_change`), где доступны и RuntimeState с токеном, и
/// LayoutController. Wayland событие фокуса не предоставляет — там
/// наблюдатель не запускается (ограничение задокументировано в
/// `myswitcher_platform::capabilities` и README).
fn spawn_focus_watcher(focus_changed: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    match detect_session_type() {
        SessionType::X11 => {
            match myswitcher_platform::spawn_active_window_watcher(stop.clone(), move |_| {
                focus_changed.store(true, Ordering::Relaxed);
            }) {
                Ok(()) => info!("X11 active window watcher spawned"),
                Err(error) => warn!("active window focus tracking unavailable: {error:#}"),
            }
        }
        // H11 / X1: Wayland — watcher кормит кэш активного окна для guard'ов
        // полей (терминалы/редакторы) на Wayland: zwlr-протокол (wlroots) или
        // org_kde_plasma_window_management (KWin). Причина отказа и влияние
        // на guard'ы watcher пишет в warn-лог и поднимает в статус
        // (`window_identity_status`).
        SessionType::Wayland => {
            if myswitcher_platform::spawn_wayland_window_watcher(stop) {
                info!(
                    "Wayland active window watcher spawned ({:?})",
                    myswitcher_platform::window_identity_status()
                );
            }
        }
        _ => debug!("window focus tracking is unavailable in this session"),
    }
}

fn spawn_layout_only_backend_thread(
    app: Arc<Mutex<DaemonApp>>,
    preferred_mode: BackendMode,
    stop: Arc<AtomicBool>,
    degraded_mode: bool,
) -> Result<std::thread::JoinHandle<()>> {
    let backend_config = { app.lock().config.backend.clone() };
    let layout_controller = create_layout_controller(preferred_mode, Some(&backend_config));
    let raw_backend_name = layout_controller.backend_name().to_string();
    let backend_name = if degraded_mode {
        format!("degraded/{raw_backend_name}")
    } else {
        raw_backend_name
    };
    // Layout-only бэкенд: ошибка опроса только репортится (last_error с
    // префиксом layout:), ввод она не гейтит, а неподтверждённая раскладка
    // в active_layout не пишется; поллинг продолжит фоновый поток ниже.
    let (initial_layout, initial_layout_error) = match layout_controller.current_layout() {
        Ok(layout) => (Some(layout), None),
        Err(error) => (None, Some(LayoutError::new(&backend_name, &error))),
    };

    // Review F2: отказ захвата X4, уже записанный в last_error до
    // degraded-старта, не затирается ни стартовым опросом, ни фоновым
    // поллингом (иначе статус теряет причину отказа). Ошибку, выставленную
    // самим опросом, поллинг по-прежнему может снять (owns_last_error).
    let mut owns_last_error = false;
    {
        let mut guard = app.lock();
        guard.set_backend(backend_name.clone(), preferred_mode);
        let preserve_refusal = matches!(
            guard.last_error.as_deref(),
            Some(message) if is_capture_refusal(message)
        );
        match (&initial_layout, &initial_layout_error) {
            (_, Some(error)) => {
                if !preserve_refusal {
                    guard.last_error = Some(format!("layout: {error}"));
                    owns_last_error = true;
                }
            }
            (Some(layout), None) => {
                guard.active_layout = layout.clone();
                if should_clear_last_error(guard.last_error.as_deref(), false) {
                    guard.last_error = None;
                }
            }
            (None, None) => {}
        }
    }

    Ok(thread::spawn(move || {
        let _progress_scope = watchdog::BackendProgressScope::enter();
        info!("layout-only backend started: {backend_name}");
        let mut consecutive_errors = 0u32;
        let heartbeat = watchdog::global_heartbeat();

        while !stop.load(Ordering::Relaxed) {
            watchdog::bump_heartbeat(&heartbeat);
            match layout_controller.current_layout() {
                Ok(layout) => {
                    consecutive_errors = 0;
                    let mut guard = app.lock();
                    if guard.active_layout != layout {
                        guard.active_layout = layout;
                        guard.mark_runtime_dirty();
                    }
                    if should_clear_last_error(guard.last_error.as_deref(), owns_last_error) {
                        guard.last_error = None;
                        owns_last_error = false;
                    }
                }
                Err(error) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors == 1 || consecutive_errors.is_multiple_of(10) {
                        warn!("layout-only backend read failed: {error:#}");
                    }
                    app.lock().last_error =
                        Some(format!("layout: {}", LayoutError::new(&backend_name, &error)));
                    owns_last_error = true;
                }
            }

            watchdog::sleep_with_progress(Duration::from_millis(750));
        }

        info!("layout-only backend stopped: {backend_name}");
    }))
}

/// T5a: all-or-nothing startup grab preflight. On the first failure every
/// device already grabbed in this pass (`0..index`) is released so the
/// caller can start the backend fully passive instead of mixing grabbed and
/// passive readers (which would duplicate forwarded input).
trait GrabDevices {
    fn grab_device(&mut self, index: usize) -> io::Result<()>;
    fn ungrab_device(&mut self, index: usize) -> io::Result<()>;
}

impl GrabDevices for [InputDevice] {
    fn grab_device(&mut self, index: usize) -> io::Result<()> {
        self[index].device.grab()
    }

    fn ungrab_device(&mut self, index: usize) -> io::Result<()> {
        self[index].device.ungrab()
    }
}

fn preflight_grab_all<G: GrabDevices + ?Sized>(
    devices: &mut G,
    count: usize,
) -> Result<(), (usize, io::Error)> {
    for index in 0..count {
        if let Err(error) = devices.grab_device(index) {
            for done in 0..index {
                let _ = devices.ungrab_device(done);
            }
            return Err((index, error));
        }
    }
    Ok(())
}

/// T5a: переключение на пассивный захват по запросу grab-watchdog'а
/// (`registry.passive_requested()`): возвращает `true` только на первом
/// переходе grab → passive, чтобы предупреждение логировалось один раз.
fn apply_passive_override(
    registry: Option<&GrabRegistry>,
    state: &mut RuntimeState,
    passive_capture: &mut bool,
) -> bool {
    if *passive_capture {
        return false;
    }
    let Some(registry) = registry else {
        return false;
    };
    if !registry.passive_requested() {
        return false;
    }
    *passive_capture = true;
    state.passive_capture = true;
    true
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
    grab_registry: Option<&GrabRegistry>,
    mut passive_capture: bool,
) -> Result<()> {
    let _progress_scope = watchdog::BackendProgressScope::enter();
    let mut backoff = RecoveryBackoff::new();
    let heartbeat = watchdog::global_heartbeat();
    // Set when a reader thread reports an error or exits, cleared once a
    // recovery attempt actually re-grabs at least one device.
    let mut reader_died = false;

    while !stop.load(Ordering::Relaxed) {
        // T5a: сердцебиение цикла (в т.ч. на простое) для dead-man watchdog'а.
        watchdog::bump_heartbeat(&heartbeat);
        if apply_passive_override(grab_registry, state, &mut passive_capture) {
            warn!("grab watchdog requested passive mode; event forwarding disabled");
        }
        // B1: на границе итерации (а не на каждом нажатии) проверяем, не
        // сменился ли конфиг через ReloadConfig, и подменяем снимок хоткеев/
        // таймингов/фич. События внутри цикла читают только Arc снимка.
        if state.sync_hotkey_snapshot(&app) {
            debug!("hotkey snapshot refreshed from reloaded configuration");
        }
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
                            "backend recovery re-enumerated and respawned {count} device reader(s)"
                        );
                        app.lock().last_error = None;
                    }
                    // Every enumerated keyboard and mouse is still held by a
                    // live reader or absent (e.g. unplugged): retry after the
                    // backoff.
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

                for event in events.into_iter() {
                    if apply_passive_override(grab_registry, state, &mut passive_capture) {
                        warn!("grab watchdog requested passive mode; event forwarding disabled");
                    }
                    // K1/M5: учёт потреблённого press'а — вместе со счётчиком
                    // ридеров это живая оценка непрочитанных press'ов
                    // (RuntimeState::unread_presses), читаемая в момент
                    // решения о откладке. Считаются те же классы событий,
                    // что и в EventQueue::count_presses (is_cursor_press).
                    if is_cursor_press(&event) {
                        state.processed_presses += 1;
                    }
                    // Ошибка обработки одного события (упавший инжект, DBus)
                    // не должна убивать цикл: в grab-режиме мёртвый цикл при
                    // живых ридерах останавливал ввод всей системы (сессия
                    // 2026-11-06). Токен сбрасывается — продолжаем со следующим.
                    watchdog::progress_tick();
                    let outcome =
                        handle_event(app.clone(), layout_controller, injector, state, event);
                    watchdog::progress_tick();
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
                    // T5a: watchdog мог снять grab уже во время обработки
                    // события — перепроверяем перед пересылкой, чтобы не
                    // продублировать ввод, который теперь идёт в систему сам.
                    if apply_passive_override(grab_registry, state, &mut passive_capture) {
                        warn!("grab watchdog requested passive mode; event forwarding disabled");
                    }
                    // В пассивном режиме ввод и так доходит до системы:
                    // переигрывать событие не нужно (и некорректно — оно бы
                    // дублировалось). Forward нужен только в grab-режиме.
                    if should_forward && !passive_capture {
                        match forward_event(injector, event) {
                            Ok(()) => {
                                // T5b: mid-word revision runs only after the
                                // physical event has been forwarded; a failed
                                // forward leaves the token/revision untouched.
                                // S5: only a fresh physical KeyPress opens a
                                // midword generation; KeyRepeat is forwarded as
                                // normal input but never triggers the hook.
                                if matches!(event, PlatformInputEvent::KeyPress { .. }) {
                                    if let Err(error) = maybe_run_midword_revision(
                                        &app,
                                        layout_controller,
                                        injector,
                                        state,
                                        event,
                                    ) {
                                        warn!("midword revision handling failed: {error:#}");
                                    }
                                }
                            }
                            Err(error) => {
                                warn!("failed to forward event: {error}");
                            }
                        }
                    }
                    watchdog::bump_heartbeat(&heartbeat);
                }
            }
            Ok(ReaderMessage::PrimarySelectionChanged { present, initial }) => {
                // Wave A3: событие watcher'а не является press-событием —
                // press-счётчик/резерв батчей не трогаем (K6/M4).
                state.note_primary_selection_changed(present, initial);
                watchdog::bump_heartbeat(&heartbeat);
            }
            Ok(ReaderMessage::Error(message)) => {
                // Mark failure on error
                health.mark_failure();
                reader_died = true;
                warn!("{message}");
                app.lock().last_error = Some(message);
                watchdog::bump_heartbeat(&heartbeat);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if apply_passive_override(grab_registry, state, &mut passive_capture) {
                    warn!("grab watchdog requested passive mode; event forwarding disabled");
                }
                // T4.1: смена активного окна, пришедшая в простое, сбрасывает
                // токен ДО ожидающего жеста одиночного тапа — иначе
                // конвертация ушла бы в новое окно.
                // Ошибки здесь (DBus/X11) не убивают цикл: warn + продолжаем.
                watchdog::progress_tick();
                if let Err(error) = consume_focus_change(&app, layout_controller, state) {
                    warn!("focus-change handling failed: {error:#}");
                }
                watchdog::progress_tick();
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
                watchdog::progress_tick();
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
                watchdog::progress_tick();
                watchdog::bump_heartbeat(&heartbeat);
                // Check health on timeout to detect stale backend
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                health.mark_failure();
                reader_died = true;
                watchdog::bump_heartbeat(&heartbeat);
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

/// B1: неизменяемый снимок конфигурационных данных, читаемых на каждом
/// событии ввода: биндинги хоткеев, тайминги жеста SplitShift и effective
/// флаги фич. Строится один раз при старте и перестраивается только при
/// ReloadConfig; горячий путь события (handle_modifier_gesture_phase,
/// accumulate_token_input) лишь клонирует Arc<HotkeySnapshot> — без
/// клонирования HotkeyBindings и без пересборки SplitShiftTimings на каждом
/// нажатии и без чтения конфига под мьютексом DaemonApp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HotkeySnapshot {
    pub hotkeys: HotkeyBindings,
    pub splitshift_timings: SplitShiftTimings,
    pub features: FeaturesConfig,
}

impl HotkeySnapshot {
    fn from_daemon(app: &DaemonApp) -> Self {
        Self {
            hotkeys: app.hotkeys.clone(),
            splitshift_timings: SplitShiftTimings::from_config(&app.config.hotkeys.timings),
            features: app.config.features,
        }
    }
}

/// B1: общий указатель на текущий снимок. Внешний Arc разделяется
/// состоянием/циклом событий, внутренний Arc<HotkeySnapshot> подменяется
/// одной записью под маленьким мьютексом только при перестройке снимка
/// (старт или ReloadConfig); горячий путь клонирует лишь Arc.
#[derive(Debug, Clone)]
pub(crate) struct HotkeySnapshotStore {
    inner: Arc<Mutex<Arc<HotkeySnapshot>>>,
}

impl HotkeySnapshotStore {
    fn new(snapshot: HotkeySnapshot) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Arc::new(snapshot))),
        }
    }

    /// Горячий путь: единственное, что делается на событие, — клонирование
    /// Arc<HotkeySnapshot> (плюс короткий лок собственного мьютекса снимка,
    /// не мьютекса DaemonApp и не конфига).
    fn load(&self) -> Arc<HotkeySnapshot> {
        self.inner.lock().clone()
    }

    /// Перестройка снимка из текущего состояния DaemonApp. Возвращает true,
    /// если конфиг изменился (ReloadConfig) и снимок был подменён.
    fn refresh_from_daemon(&self, app: &DaemonApp) -> bool {
        let current = self.load();
        let timings = SplitShiftTimings::from_config(&app.config.hotkeys.timings);
        if current.hotkeys == app.hotkeys
            && current.splitshift_timings == timings
            && current.features == app.config.features
        {
            return false;
        }
        *self.inner.lock() = Arc::new(HotkeySnapshot {
            hotkeys: app.hotkeys.clone(),
            splitshift_timings: timings,
            features: app.config.features,
        });
        true
    }
}

/// F15: отложенные мутации DaemonApp за одно событие ввода. Фазы события
/// (жест, накопление, граница, диспетчеризация) не берут мьютекс демона
/// повторно на каждый исход — они складывают изменения сюда, а
/// [`EventCommit::apply`] применяет их одним лок-скоупом в конце
/// handle_event. Вместе с единственным скоупом решения на границе слова это
/// даёт не более двух захватов мьютекса DaemonApp на событие (раньше
/// монолит handle_event держал 14 вызовов app.lock()).
#[derive(Debug)]
pub(crate) struct EventCommit {
    /// Число press-событий (нажатие/автоповтор), учтённых в статистике.
    keystrokes: u64,
    /// Фидбек false-positive, снятый с state при backspace.
    false_positive: Option<RecentAutoCorrection>,
    /// Исход события для статистики/active_layout/last_error.
    outcome: EventOutcomeCommit,
}

/// F15: наблюдаемый исход события, применяемый в общем скоупе коммита.
#[derive(Debug, Default)]
enum EventOutcomeCommit {
    /// Исхода для DaemonApp нет (ранний возврат, Deferred/Cancelled —
    /// record_deferred/record_cancelled ничего не пишут).
    #[default]
    None,
    /// Классификация решения без замены (Keep/Bypass/технический токен,
    /// payload-less Replace).
    Observation(Decision),
    Suppressed,
    Raced,
    /// Применённая авто-замена на границе: статистика + active_layout +
    /// сброс last_error + звук; decision возвращается вызывающему для
    /// remember_auto_correction (false-positive фидбек по backspace).
    BoundaryApplied {
        decision: Decision,
        target_layout: Layout,
        remember_word: String,
    },
    /// Сорвавшаяся инъекция на границе: record_failed + last_error (+
    /// backend_failure при исчерпанной verify-петле).
    Failed {
        message: String,
        verify_exhausted: bool,
    },
}

impl Default for EventCommit {
    fn default() -> Self {
        Self {
            keystrokes: 0,
            false_positive: None,
            outcome: EventOutcomeCommit::None,
        }
    }
}

impl EventCommit {
    fn is_empty(&self) -> bool {
        self.keystrokes == 0
            && self.false_positive.is_none()
            && matches!(self.outcome, EventOutcomeCommit::None)
    }

    /// Единственный (второй после скоупа решения на границе) захват
    /// мьютекса DaemonApp на событие: все накопленные фазами изменения
    /// применяются одним скоупом. Пустой коммит мьютекс не трогает.
    /// Возвращает decision применённой авто-замены для
    /// remember_auto_correction на state.
    fn apply(self, app: &Arc<Mutex<DaemonApp>>) -> Option<(String, Decision)> {
        if self.is_empty() {
            return None;
        }
        let mut post = None;
        let mut guard = app.lock();
        if self.keystrokes > 0 {
            guard.stats.record_keystrokes(self.keystrokes);
        }
        if let Some(feedback) = &self.false_positive {
            guard.observe_false_positive_feedback(&feedback.typed_token, &feedback.decision);
        }
        match self.outcome {
            EventOutcomeCommit::None => {}
            EventOutcomeCommit::Observation(decision) => {
                guard.record_decision_observation(&decision);
            }
            EventOutcomeCommit::Suppressed => guard.record_suppressed(),
            EventOutcomeCommit::Raced => guard.record_raced(),
            EventOutcomeCommit::BoundaryApplied {
                decision,
                target_layout,
                remember_word,
            } => {
                guard.record_applied(&decision, false, &target_layout);
                guard.last_error = None;
                // T2.6: звук сопровождает автозамену (spawn detached, ошибки
                // воспроизведения — тихо в last_error).
                guard.play_switch_sound();
                post = Some((remember_word, decision));
            }
            EventOutcomeCommit::Failed {
                message,
                verify_exhausted,
            } => {
                guard.record_failed();
                guard.last_error = Some(message);
                if verify_exhausted {
                    guard.stats.record_backend_failure();
                }
            }
        }
        post
    }
}

fn handle_event(
    app: Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: PlatformInputEvent,
) -> Result<bool> {
    // B1: единственное чтение снимка хоткеев/таймингов/фич на событие —
    // клонирование Arc, без мьютекса DaemonApp.
    let snapshot = state.hotkey_snapshot(&app);
    let mut commit = EventCommit::default();
    let result = handle_event_phases(
        &app,
        layout_controller,
        injector,
        state,
        event,
        &snapshot,
        &mut commit,
    );
    // F15: коммит применяется и при ошибке фазы — статистика нажатия,
    // зафиксированная до сбоя, не теряется (как и раньше).
    if let Some((typed_token, decision)) = commit.apply(&app) {
        // T5.1: decision перемещается без clone() — клон уносил explanation
        // со всеми кандидатами. remember хранит решение для false-positive
        // фидбека по backspace.
        state.remember_auto_correction(typed_token, decision);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn handle_event_phases(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: PlatformInputEvent,
    snapshot: &HotkeySnapshot,
    commit: &mut EventCommit,
) -> Result<bool> {
    prepare_event_state(app, layout_controller, injector, state, &event)?;

    if handle_mouse_event(state, &event) {
        return Ok(false);
    }

    let key = match handle_modifier_gesture_phase(
        app,
        layout_controller,
        injector,
        state,
        &event,
        snapshot,
        commit,
    )? {
        GesturePhaseOutcome::EarlyReturn(should_forward) => return Ok(should_forward),
        GesturePhaseOutcome::Ready { key } => key,
    };

    match accumulate_token_input(
        app,
        layout_controller,
        state,
        &event,
        key,
        &snapshot.hotkeys,
        commit,
    )? {
        TokenAccumulationOutcome::Done(should_forward) => Ok(should_forward),
        TokenAccumulationOutcome::Boundary { ch, key } => {
            // в grab-режиме Applied-замена сама печатает
            // предполагаемый знак границы под целевой раскладкой и глотает
            // физическую клавишу границы — иначе после переключения раскладки
            // пересланный физический key напечатал бы другую пунктуацию.
            handle_word_boundary(app, layout_controller, injector, state, ch, key, commit)
        }
    }
}

/// Фаза пролога события (до обработки самого ввода): смена активного окна,
/// отмена отложенной замены новым вводом и опрос истечения окна одиночного
/// тапа Shift. Ошибки опроса фокуса/жеста пробрасываются как раньше.
fn prepare_event_state(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: &PlatformInputEvent,
) -> Result<()> {
    // T4.1: смена активного окна — граница слова: токен, контекст окна и
    // ожидающие жесты Shift сбрасываются до обработки события и до жеста
    // одиночного тапа (иначе конвертация ушла бы в новое окно).
    consume_focus_change(app, layout_controller, state)?;

    // K1: отложенная с границы автозамена отменяется любым новым вводом
    // (нажатие/автоповтор клавиши или клик мыши): курсор мог сместиться, и
    // backspaces отложенной замены стёрли бы чужой текст. Отпускания клавиш
    // курсор не двигают — жест не отменяют.
    if state.pending_replacement.is_some() && event_moves_cursor(event) {
        debug!("deferred boundary replacement cancelled: new input arrived");
        // Терминальный Cancelled единственного Deferred: статистика и
        // active_layout не двигаются (pending снят ровно один раз).
        // F15: record_cancelled — no-op (ничего не пишет), поэтому мьютекс
        // DaemonApp здесь не берётся вовсе.
        state.pending_replacement = None;
        // L2: отмена отложенной замены инвалидирует запись завершённого
        // слова, кроме нажатий модификаторов: тапы Shift жеста DoubleShift
        // сами снимают pending, но должны дочитать запись для force-relayout.
        if !event.key().is_some_and(is_modifier_key) {
            state.completed_word = None;
        }
    }

    // T3.3: жест одиночного тапа Shift с истёкшим окном конвертирует слово
    // ДО обработки нового события: событие после окна (буква следующего
    // слова, второй тап, клик) не должно ни отменить уже распознанный жест,
    // ни изменить токен до конвертации.
    poll_single_shift_expiry(app, layout_controller, injector, state, Instant::now())?;
    Ok(())
}

/// Фаза мышиных событий (Caramba parity): press — граница слова с отменой
/// незавершённых жестов Shift и запоминанием кнопки трекером выделения;
/// drag motion кормит трекер жеста выделения; release обновляет маркер
/// жеста выделения. Возвращает true, если событие мышиное (handle_event
/// вернёт Ok(false), не переадресуя его).
fn handle_mouse_event(state: &mut RuntimeState, event: &PlatformInputEvent) -> bool {
    // Caramba parity: a mouse button press is a word boundary — the current
    // token and its context are fully reset (like navigation keys). Mouse
    // events are never re-injected, so they are not forwarded either.
    if let PlatformInputEvent::MousePress { button } = event {
        // L3: дублирующий press той же кнопки от второго узла (event4 Mouse +
        // event5 Touchpad), пока кнопка уже зажата, игнорируется целиком: не
        // сбрасывает накопленное движение жеста, не чистит токен/маркер
        // drag-end и не отменяет незавершённые жесты Shift. Новый press после
        // завершённого release (быстрый двойной клик, клик после drag) не
        // подавляется.
        if !state.selection_gesture.on_press(*button) {
            return true;
        }
        // X5: трекер жеста выделения запоминает кнопку; сам press, как
        // раньше, — граница слова и отмена незавершённых жестов Shift.
        // M6/M27: любой новый press мыши (в том числе обычный клик после
        // прежнего drag/двойного клика) снимает маркер свежести выделения:
        // маркер снова ставит только завершённый жест на release.
        state.mouse_drag_end = None;
        state.clear_token();
        // L3: обычный press мыши инвалидирует/израсходует прежнее
        // выделение; завершённый drag/double-click re-arm'ит его на release.
        state.mark_selection_consumed(Instant::now());
        // Клик мыши между тапами — тоже ввод: отменяет незавершённый
        // DoubleShift (T1.5) и одиночный тап (T3.3).
        state.cancel_shift_gestures();
        return true;
    }
    if let PlatformInputEvent::MouseDragMotion { .. } = event {
        // X5: движение с зажатой кнопкой — не клавиша и не ход курсора
        // сам по себе: отложенную замену не отменяет, не пересылается,
        // только кормит трекер жеста выделения.
        state.selection_gesture.on_motion();
        return true;
    }
    if let PlatformInputEvent::MouseRelease { button } = event {
        // X5/K12 (a): маркер активности выделения ставится по настоящему
        // жесту — drag ЛКМ, двойной клик ЛКМ или явное клавиатурное
        // расширение выделения (Shift+стрелки/Home/End/PageUp/PageDown,
        // Ctrl+A); обычный клик (установка каретки) маркер не ставит, и
        // stale selection из вечного primary не подхватывается жестом
        // DoubleShift.
        let now = Instant::now();
        if state.selection_gesture.on_release(*button, now) {
            state.note_mouse_drag_end(now);
            // L2: завершение drag/двойного клика инвалидирует запись.
            state.completed_word = None;
            // Диагностика без текста выделения; только в момент установки
            // маркера, не на обычном отпускании/движении.
            info!("selection gesture marker set: mouse");
        }
        return true;
    }
    false
}

/// Исход фазы модификаторов/жестов: `EarlyReturn(should_forward)` завершает
/// handle_event, `Ready` передаёт клавишу дальше.
enum GesturePhaseOutcome {
    EarlyReturn(bool),
    Ready { key: Key },
}

/// Фаза модификаторов и жестов: учёт нажатий для статистики (B1/F15:
/// складывается в [`EventCommit`] без мьютекса DaemonApp), извлечение
/// клавиши, состояние модификаторов, DoubleShift/одиночный тап Shift и
/// хоткеи. Хоткеи, тайминги и фичи читаются из неизменяемого снимка
/// (Arc<HotkeySnapshot>), переданного с уровня события. Все ранние возвраты
/// прежнего тела (Ok(false)/Ok(true)) упакованы в
/// [`GesturePhaseOutcome::EarlyReturn`]; мьютекс DaemonApp в этой фазе не
/// берётся вовсе.
fn handle_modifier_gesture_phase(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: &PlatformInputEvent,
    snapshot: &HotkeySnapshot,
    commit: &mut EventCommit,
) -> Result<GesturePhaseOutcome> {
    // Count every press-phase event (presses and auto-repeats) processed by
    // the daemon, regardless of whether it is later consumed by a hotkey.
    if event.is_press() {
        commit.keystrokes += 1;
    }

    let Some(key) = event.key() else {
        return Ok(GesturePhaseOutcome::EarlyReturn(false));
    };
    // K12 (a): клавиатурная активность (не-модификаторное нажатие/автоповтор)
    // делает выделение неактивным: набор после drag'а означает, что
    // пользователь уже печатает, и primary selection — чужой старый текст.
    // Модификаторы не считаются: тапы Shift самого жеста DoubleShift не
    // должны «состарить» выделение, которое жест конвертирует. L3: явное
    // клавиатурное расширение выделения (Shift+навигация, Ctrl+A) — тоже
    // жест выделения: обновляет маркер свежести вместо старения.
    if event.is_press() && !is_modifier_key(key) {
        let now = Instant::now();
        if is_selection_extension_key(key, &state.modifiers) {
            if matches!(event, PlatformInputEvent::KeyPress { .. }) {
                info!("selection gesture marker set: keyboard");
            }
            state.note_mouse_drag_end(now);
            state.completed_word = None;
            // Wave A3.1: клавиатурное расширение выделения (Shift+стрелки/
            // Ctrl+A) — явный новый выбор: он сбрасывает устаревший токен и
            // в fallback-режиме без watcher'а, чтобы DoubleShift не ушёл в
            // word-путь вместо свежего выделения (note_mouse_drag_end уже
            // сбросил selection_consumed).
            state.clear_token();
        } else {
            state.note_keyboard_press(now);
        }
    }
    let value: i32 = if event.is_press() { 1 } else { 0 };
    state.modifiers.update(key, value);

    if state.consume_suppressed_release(key, value) {
        return Ok(GesturePhaseOutcome::EarlyReturn(false));
    }

    // B1: горячий путь читает только снимок (Arc), не конфиг и не hotkeys
    // под мьютексом DaemonApp.
    let hotkeys = &snapshot.hotkeys;
    let splitshift_timings = snapshot.splitshift_timings;
    let features = snapshot.features;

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
            PlatformInputEvent::MousePress { .. }
            | PlatformInputEvent::MouseRelease { .. }
            | PlatformInputEvent::MouseDragMotion { .. } => {
                unreachable!("mouse events are filtered out by event.key() above")
            }
        };
        // K12 (a): один now для решения жеста и проверки свежести выделения.
        let now = Instant::now();
        let shift_side = ShiftSide::from_key(key).expect("shift branch");
        let mut double_shift_release_handled = false;
        match state.check_double_shift(shift_side, phase, now, &splitshift_timings) {
            DoubleShiftCheck::Fired => {
                // T2/M8: нажатие второго тапа уже переадресовано в grab-режиме —
                // отпускание обязано уйти в систему ДО инъекции конвертации,
                // иначе композитор применит Shift к перенабору (верхний регистр).
                if state.take_forwarded_double_shift_tap(key) {
                    injector.emit_key_release(key)?;
                }
                info!("DoubleShift detected, routing conversion");
                // Конфликт с одиночным тапом (T3.3) — в пользу двойного:
                // двойной детект видит оба тапа; ожидающий истечения окна
                // одиночный жест отменён ещё на нажатии второго тапа.
                state.cancel_single_shift();
                // T2: жест срабатывает на отпускании второго тапа; само
                // событие отпускания поглощается ниже (его нажатие уже
                // поглощено как SecondTapPending).
                //
                // Wave A3: маршрут DoubleShift.
                // * watcher ext-data-control активен (`primary_selection_present
                //   = Some(_)`): приоритет активного слова — непустой
                //   токен/completed_word идут word-путём; иначе presence
                //   primary selection ведёт в selection-путь (без 5-с окна:
                //   выделение могло быть сделано когда/кем угодно, в т.ч.
                //   в чужом файле). Смену primary watcher уже сбросил токен.
                // * watcher недоступен (`None`) — прежний gesture-гейт
                //   свежести (drag/двойной клик/Shift+навигация/Ctrl+A),
                //   чтобы fallback работал как до Wave A3.
                // * флаг doubleshift_selection=false — чтения primary нет,
                //   всегда последнее слово.
                // Чтение primary — БЕЗ мьютекса DaemonApp (T3 (b)); внешний
                // подпроцесс ограничен таймаутом 250 мс.
                let token_active = !state.token.is_empty() || state.completed_word.is_some();
                let route = doubleshift_selection_route(
                    token_active,
                    state.primary_selection_present,
                    state.selection_input_active(now),
                    state.mouse_drag_end,
                    state.last_primary_offer_at,
                    now,
                    state.selection_consumed,
                    features.doubleshift_selection,
                );
                let selection = match route {
                    DoubleShiftSelectionRoute::Word => {
                        if features.doubleshift_selection
                            && state.primary_selection_present.is_none()
                        {
                            debug!(
                                "DoubleShift: primary selection is not active (no fresh selection gesture), \
                                 converting last word"
                            );
                        }
                        None
                    }
                    DoubleShiftSelectionRoute::WatcherSelection
                    | DoubleShiftSelectionRoute::GestureSelection => {
                        let reader = state.doubleshift_selection_reader;
                        match reader() {
                            Ok(Some(selection)) => Some(selection),
                            Ok(None) => {
                                debug!(
                                    "DoubleShift: primary selection is empty, converting last word"
                                );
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
                    }
                    DoubleShiftSelectionRoute::FallbackSelection => {
                        // L3: свежий жест без свежего primary offer (Ctrl+A в
                        // Firefox) никогда не читает старый primary: guarded
                        // Ctrl+C с self-check или безопасный no-op.
                        let window = state.capture_selection_fallback_window_context();
                        run_ctrl_c_selection_fallback(
                            app,
                            layout_controller,
                            injector,
                            state,
                            window.as_ref(),
                            features.selection_pure_relayout,
                        )?;
                        return Ok(GesturePhaseOutcome::EarlyReturn(false));
                    }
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
                    // маркер свежести primary потрачен этим
                    // жестом — сброс ДО конвертации (и на её ошибочном пути
                    // тоже, поэтому раньше вызова с `?`): иначе второй жест в
                    // том же окне принял бы устаревший primary за «свежий».
                    state.mouse_drag_end = None;
                    convert_prepared_selection(
                        app,
                        layout_controller,
                        injector,
                        state,
                        &selection,
                        selected_text::SelectionConversionStrategy::for_doubleshift(
                            features.selection_pure_relayout,
                        ),
                        &selected_text::NoopPrimarySelectionStore,
                        true,
                        &selected_text::PlatformPasteClipboard,
                    )?;
                    // Событие жеста поглощено в любом исходе — ввод не
                    // переадресуется приложению.
                    return Ok(GesturePhaseOutcome::EarlyReturn(false));
                }
                trigger_last_word_conversion(app, layout_controller, injector, state, "DoubleShift")?;
                return Ok(GesturePhaseOutcome::EarlyReturn(false));
            }
            DoubleShiftCheck::SecondTapPending => {
                // T2/M8: в grab-режиме нажатие второго тапа больше не
                // поглощается — оно уходит в систему (как модификатор при
                // удержании или чужой клавише), а жест всё ещё решается на
                // отпускании. В пассивном захвате событие и так доходит до
                // системы — не дублируем. Одиночный тап отменяется сразу:
                // конфликт решён в пользу двойного.
                if !state.passive_capture {
                    injector.emit_key_press(key)?;
                    state.note_forwarded_double_shift_tap(key);
                }
                state.cancel_single_shift();
                return Ok(GesturePhaseOutcome::EarlyReturn(false));
            }
            DoubleShiftCheck::Cancelled => {
                // T2/M8: удержание не меньше hold_cancel отменило жест, но
                // физическое нажатие второго тапа уже ушло в систему —
                // симметрично отпускаем его.
                if state.take_forwarded_double_shift_tap(key) {
                    injector.emit_key_release(key)?;
                }
                return Ok(GesturePhaseOutcome::EarlyReturn(false));
            }
            DoubleShiftCheck::Ignore => {
                if phase == KeyPhase::Release && state.take_forwarded_double_shift_tap(key) {
                    // M8: pending-жест снят чужой клавишей/кликом или другим
                    // Shift, но нажатие второго тапа уже было переадресовано —
                    // физическое отпускание тоже должно дойти до системы.
                    if !state.passive_capture {
                        injector.emit_key_release(key)?;
                    }
                    double_shift_release_handled = true;
                }
            }
        }
        // Одиночный тап (T3.3, Д4): тапы Shift кормят вторую стейт-машину
        // при включённом features.singleshift. Жест срабатывает только при
        // истечении окна без второго тапа (poll_single_shift_expiry); второй
        // тап в окне распознаётся двойным выше и отменяет одиночный, чужие
        // клавиши и клики отменяют его через cancel_shift_gestures.
        if features.singleshift {
            state.track_single_shift(
                shift_side,
                phase,
                Instant::now(),
                splitshift_timings.hold_cancel,
            );
        }
        if double_shift_release_handled {
            return Ok(GesturePhaseOutcome::EarlyReturn(false));
        }
    }

    if value == 0 {
        return Ok(GesturePhaseOutcome::EarlyReturn(true));
    }

    // Любая другая клавиша между тапами отменяет DoubleShift (T1.5) и
    // одиночный тап (T3.3): токен и позиция курсора меняются.
    if !matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT) {
        state.cancel_shift_gestures();
    }

    // M11: хоткей срабатывает только на свежем KeyPress, не на автоповторе
    // (KeyRepeat): удержание клавиши не должно повторять действие. Повтор
    // проходит обычным путём ввода и переадресуется как раньше.
    let fresh_key_press = matches!(event, PlatformInputEvent::KeyPress { .. });
    if fresh_key_press {
        if let Some((action, consumed_keys)) =
            hotkeys.action_for_press(key, state.hotkey_modifiers())
        {
            // Пассивный захват: ввод не изымается, системный аккорд (Alt+Shift)
            // переключает раскладку сам — демону дублировать переключение нельзя,
            // иначе раскладка прыгает дважды (net-zero/хаос). Остальные действия
            // (конвертация слова/выделения, тумблер) инжекцией не конфликтуют.
            if action == HotkeyAction::SwitchLayout && state.passive_capture {
                return Ok(GesturePhaseOutcome::EarlyReturn(true));
            }
            // M9: хоткей поглощает только нажатие сработавшей клавиши, поэтому
            // и отпускание поглощается только для неё; отпускания уже
            // переадресованных модификаторов аккорда не подавляются.
            state.mark_consumed_releases(consumed_keys);
            // Сработавший хоткей (в том числе комбо на Shift) отменяет
            // незавершённый DoubleShift (T1.5) и одиночный тап (T3.3).
            state.cancel_shift_gestures();
            // L2: любой хоткей, кроме конвертации последнего слова, инвалидирует
            // запись завершённого слова; ConvertLastWord обслуживает её сам
            // (непустой токен — инвалидация, пустой — relayout/обновление).
            if action != HotkeyAction::ConvertLastWord {
                state.completed_word = None;
            }
            execute_hotkey_action(app, action, layout_controller, injector, state, key)?;
            return Ok(GesturePhaseOutcome::EarlyReturn(false));
        }
    }

    Ok(GesturePhaseOutcome::Ready { key })
}

/// Исход фазы накопления токена: `Done(should_forward)` — ранний возврат
/// из handle_event (пересылка как есть); `Boundary { ch, key }` — встречена
/// граница слова (с физической клавишей события), `state.token_layout` уже
/// обновлён, решение и замена — в фазе границы.
enum TokenAccumulationOutcome {
    Done(bool),
    Boundary { ch: char, key: Key },
}

/// Фаза накопления токена: инвалидация записи завершённого слова, гейты
/// блокирующих модификаторов/backspace/навигации, синхронизация раскладки
/// (TTL-кэш), remap клавиши в символ и классификация границы. Символ
/// дописывается в токен здесь же; граница передаётся в
/// [`handle_word_boundary`]. Локи DaemonApp — только в ветке backspace-фидбека
/// (через note_layout_error внутри ошибок sync_layout) в прежнем порядке.
fn accumulate_token_input(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    state: &mut RuntimeState,
    event: &PlatformInputEvent,
    key: Key,
    hotkeys: &HotkeyBindings,
    commit: &mut EventCommit,
) -> Result<TokenAccumulationOutcome> {
    // L2: любое не-модификаторное нажатие клавиши (backspace включён)
    // инвалидирует запись завершённого слова. Стоит ПОСЛЕ хоткеев: hotkey
    // последнего слова на пустом буфере сам читает запись; для остальных
    // клавиш инвалидация выполняется до изменения токена/границы.
    if event.is_press() && !is_modifier_key(key) {
        state.completed_word = None;
    }

    if state.modifiers.has_blocking_modifier() {
        state.clear_token();
        return Ok(TokenAccumulationOutcome::Done(true));
    }

    if key == Key::KEY_BACKSPACE {
        // F15: фидбек false-positive применяется в общем коммите события,
        // а не отдельным захватом мьютекса DaemonApp здесь.
        if let Some(feedback) = state.take_recent_false_positive() {
            commit.false_positive = Some(feedback);
        }
        state.pop_token_char();
        return Ok(TokenAccumulationOutcome::Done(true));
    }

    if is_editing_or_navigation_key(key) {
        state.clear_token();
        return Ok(TokenAccumulationOutcome::Done(true));
    }

    let token_layout = if state.token.is_empty() {
        state.capture_window_context();
        // T3 (a): начало нового токена — раскладка из TTL-кэша, если свежая
        // (внешний вызов не на каждое нажатие буквы).
        // Ошибка опроса: токен пуст, текущая клавиша переадресуется как
        // есть; следующее нажатие повторит опрос (кэш не отравлен).
        match sync_layout(state, layout_controller, app, LayoutPollMode::Cached) {
            Ok(layout) => layout,
            Err(error) => {
                note_layout_error(app, &error);
                return Ok(TokenAccumulationOutcome::Done(true));
            }
        }
    } else {
        // T1.6 (c), паритет Caramba: если в середине слова раскладка сменилась
        // внешне (системный свитч мимо демона), слово набрано в двух
        // раскладках — конвертировать его целиком нельзя, токен сбрасывается.
        // Текущая клавиша переадресуется приложению; новое слово начнётся со
        // следующей буквы уже в фактически активной раскладке.
        // T3 (a): как и в начале токена — из TTL-кэша; фактический свитч
        // внутри TTL-окна всё равно будет пойман ре-опросом перед заменой.
        // Ошибка опроса посреди токена: раскладка неизвестна — решение по
        // такому токену недопустимо, токен сбрасывается (safe default),
        // клавиша переадресуется; новое слово начнётся со следующей.
        let current_layout =
            match sync_layout(state, layout_controller, app, LayoutPollMode::Cached) {
                Ok(layout) => layout,
                Err(error) => {
                    note_layout_error(app, &error);
                    state.clear_token();
                    return Ok(TokenAccumulationOutcome::Done(true));
                }
            };
        if current_layout != state.token_layout {
            debug!(
                "layout changed externally mid-token ({} -> {}); resetting token",
                state.token_layout.as_code(),
                current_layout.as_code()
            );
            state.clear_token();
            return Ok(TokenAccumulationOutcome::Done(true));
        }
        state.token_layout.clone()
    };

    let Some(ch) = myswitcher_platform::key_to_char(
        token_layout.clone(),
        key,
        state.modifiers.shift(),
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
        return Ok(TokenAccumulationOutcome::Done(true));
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
        return Ok(TokenAccumulationOutcome::Boundary { ch, key });
    }

    state.token.push(ch);
    Ok(TokenAccumulationOutcome::Done(true))
}

/// Фаза границы слова: обязательный Force-ре-опрос раскладки, изъятие
/// токена (с сохранением срезанного хвостового дефиса), пустое слово,
/// решение движка под мьютексом DaemonApp и развилка «замена/наблюдение».
/// Возвращает, переадресовывать ли физическую клавишу границы (см.
/// [`dispatch_boundary_conversion`]); все прежние исходы были `Ok(true)`.
fn handle_word_boundary(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    ch: char,
    key: Key,
    commit: &mut EventCommit,
) -> Result<bool> {
    if state.token.is_empty() {
        return Ok(true);
    }

    // T3 (a): перед принятием решения о Replace — всегда ре-опрос
    // раскладки: буквы пути идут по TTL-кэшу, и внешний
    // системный свитч, случившийся внутри TTL-окна, здесь ещё не виден.
    // Замена стирает и перепечатывает текст — выполняется только по
    // фактически активной раскладке; расхождение — тот же гейт T1.6 (c):
    // слово набрано в двух раскладках, конвертировать целиком нельзя.
    // M5: ошибка Force-опроса на границе сбрасывает токен и пропускает
    // замену — старый буфер не должен смешиваться со следующим словом
    // (иначе неверное число backspace/порча текста на следующей замене).
    let actual_layout =
        match sync_layout(state, layout_controller, app, LayoutPollMode::Force) {
            Ok(layout) => layout,
            Err(error) => {
                note_layout_error(app, &error);
                warn!(
                    "boundary replacement aborted: layout poll failed, token reset"
                );
                state.clear_token();
                return Ok(true);
            }
        };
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
    // Паритет Caramba: завершающий '-' не входит
    // в слово — конвертируется токен без него. Сам дефис остаётся на
    // экране: он входит в область стирания (original_token) и дописывается
    // за заменой.
    let (word, hyphen_suffix) = split_trailing_hyphen(&token);
    // Копия хвоста до передачи token по значению в фазу диспетчеризации.
    let hyphen_suffix = hyphen_suffix.to_string();
    if word.is_empty() {
        // Токен состоял из одних дефисов — слова нет, конвертировать нечего.
        // L2: непустая граница всё равно фиксирует оригинал на экране.
        let record = CompletedWord {
            on_screen: token.clone(),
            token_layout: state.token_layout.clone(),
            boundary: Some(ch),
        };
        state.restore_token_buffer(token);
        state.completed_word = Some(record);
        return Ok(true);
    }

    // K6 (b): замер счётчика press'ов ДО решения — всё, что ридер успел
    // забрать к этому моменту, в замер входит; всё, что придёт после,
    // выявится дельтой в replace_last_token (ReplacementRaced).
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);

    let (decision, decided_word, punct_suffix, replace_on_enter, timings) = {
        let mut guard = app.lock();
        // T4.2: тайминги — с учётом профиля приложения активного окна;
        // снимаются ДО decision_context_take, который забирает
        // token_window без клонирования строк (T5.1).
        let timings = SwitchTimings::for_window(&guard.config, state.token_window.as_ref());
        // контекст окна забирается один раз; decide_with_punct_peel
        // клонирует его только при реальном втором решении (префикс).
        let context = state.decision_context_take(state.token_layout.clone(), false);
        // CW2-B5: автоматическая граница слова демона — Keep-решения не
        // собирают DecisionExplanation (Replace и ручные пути — как раньше).
        let (decision, decided_word, punct_suffix) =
            myswitcher_core::engine::with_auto_keep_explanation_skipped(|| {
                decide_with_punct_peel(
                    &mut guard,
                    word,
                    state.token_layout.clone(),
                    context,
                )
            });
        (
            decision,
            decided_word,
            punct_suffix,
            guard.config.engine.replace_on_enter,
            timings,
        )
    };

    let should_replace = matches!(decision.action, DecisionAction::Replace)
        && boundary_supports_replace(ch, replace_on_enter);

    // L2: запись завершённого слова по исходу границы. По умолчанию —
    // ОРИГИНАЛ (Keep/Suppressed/Raced/Failed экран не переписывают);
    // Applied в диспетчеризации заменяет её на replacement в целевой раскладке.
    let completed_record = Some(CompletedWord {
        on_screen: token.clone(),
        token_layout: state.token_layout.clone(),
        boundary: Some(ch),
    });

    if should_replace {
        let forward_boundary_key = dispatch_boundary_conversion(
            app,
            layout_controller,
            injector,
            state,
            ch,
            key,
            token,
            decided_word,
            &hyphen_suffix,
            punct_suffix,
            decision,
            timings,
            press_counter_at_decision,
            completed_record,
            commit,
        )?;
        return Ok(forward_boundary_key);
    }

    // Граница без замены (Keep/Bypass/технический токен или Replace,
    // отклонённый boundary_supports_replace): классификация решения
    // учитывается как на прочих путях входа — иначе
    // bypassed_contexts/skipped_technical молча недосчитываются.
    // F15: наблюдение уходит в общий коммит события (один захват мьютекса).
    commit.outcome = EventOutcomeCommit::Observation(decision);

    // L2: restore_token_buffer вызывает clear_token, сбрасывающий запись —
    // поэтому новая запись ставится ПОСЛЕ возврата буфера.
    state.restore_token_buffer(token);
    state.completed_word = completed_record;
    Ok(true)
}

/// Фаза диспетчеризации замены на границе слова: payload-less Replace,
/// отложенная замена (непрочитанные press'ы за границей), вызов
/// [`replace_last_token`] и учёт исхода инъекции. Ранние выходы
/// (payload-less/Deferred) финализируют токен-буфер сами, как и прежний
/// `return`; успешный исход доходит до общей финализации в конце. Порядок
/// блокировок DaemonApp сохранён.
///
/// Возвращает, переадресовывать ли физическую клавишу границы: `false`, когда
/// grab-режим и Applied-замена уже напечатала знак границы синтетически
/// (пересылка «сырой» клавиши после переключения раскладки напечатала бы
/// другую пунктуацию); `true` во всех остальных случаях.
// 14 параметров — данные решённой границы, нужные на разных исходах
// инъекции; группировка в структуру не добавила бы ясности.
#[allow(clippy::too_many_arguments)]
fn dispatch_boundary_conversion(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    ch: char,
    boundary_key: Key,
    token: String,
    decided_word: String,
    hyphen_suffix: &str,
    punct_suffix: String,
    decision: Decision,
    timings: SwitchTimings,
    press_counter_at_decision: u64,
    mut completed_record: Option<CompletedWord>,
    commit: &mut EventCommit,
) -> Result<bool> {
    // D15: решение Replace без payload — аномалия движка. Вместо
    // `?` (ошибка уходила в бэкенд-цикл и слово терялось) замена
    // отменяется с сохранением состояния: слово фиксируется
    // завершённым оригиналом (как при отказе опроса раскладки),
    // буфер токена возвращается, наблюдение учитывается.
    let Some(replacement) = decision.replacement.clone() else {
        warn!(
            "replace decision without replacement payload (word_len={}); word kept",
            decided_word.chars().count()
        );
        // F15: наблюдение применяется в общем коммите события.
        commit.outcome = EventOutcomeCommit::Observation(decision);
        state.restore_token_buffer(token);
        state.completed_word = completed_record;
        return Ok(true);
    };
    // за заменой — приклеенная пунктуация (если префикс
    // решил она, а не целое слово) и срезанный дефис.
    let replacement = format!("{replacement}{punct_suffix}{hyphen_suffix}");
    let target_layout = decision
        .target_layout
        .clone()
        .unwrap_or_else(|| state.token_layout.clone());

    // K1/M4: за событием-границей стоят непрочитанные press-события
    // (пользователь продолжает набор) — инъекция замены (backspaces +
    // перенабор) перемешалась бы с его вводом. Оценка живая (на момент
    // решения, не снапшот перед событием): press, засчитанный ридером
    // во время Force-опроса раскладки выше, тоже виден. Замена
    // откладывается до ближайшей тишины: сейчас ввод не трогаем
    // вообще, граница переадресуется приложению как обычно.
    let unread_presses = state.unread_presses();
    if unread_presses > 0 {
        debug!(
            "boundary replacement deferred: {unread_presses} unread press events behind the boundary"
        );
        // Исход пока нетерминальный Deferred: статистика и
        // active_layout не пишутся; отложенная замена разрешится
        // ровно в один Applied/Cancelled в execute_deferred_replacement
        // / отмене по новому вводу. Прямой вызов (M3): исход здесь
        // известен на этапе компиляции — диспетчеризация по
        // константе была недостижимыми ветками, а record_outcome
        // оставался мёртвым кодом. F15: record_deferred — no-op,
        // мьютекс DaemonApp не берётся.
        // L2: отложенная замена НЕ пишет запись завершённого слова
        // (экран ещё показывает оригинал, исход неизвестен) —
        // явная инвалидация записи.
        state.completed_word = None;
        state.pending_replacement = Some(DeferredReplacement {
            original_token: token.clone(),
            boundary: ch,
            // отложено решённое слово (префикс, если целое
            // слово с приклеенной пунктуацией не конвертировалось).
            word: decided_word,
            replacement,
            target_layout: target_layout.clone(),
            timings,
            decision,
            retries: 0,
        });
        state.restore_token_buffer(token);
        return Ok(true);
    }

    // T5b grab-mode boundary: handle_event runs BEFORE the loop forwards the
    // physical boundary key, so on screen the token is not followed by the
    // boundary char yet. Erasing/retyping with boundary included would make
    // backspace_count one too large (eating the last letter / preceding
    // character) and then duplicate the boundary once the physical key is
    // forwarded. In passive capture the physical boundary already reached the
    // app, so it stays in the replacement area. Deferred replacement keeps
    // `boundary: ch` because by idle time the boundary has been forwarded.
    let replace_boundary = state.passive_capture.then_some(ch);
    // в grab-режиме loop переадресует физическую клавишу
    // границы ПОСЛЕ handle_event — когда раскладка уже переключена на целевую.
    // «Сырая» клавиша напечатала бы символ целевой раскладки ('.' → «ю»),
    // а не знак, набранный пользователем. Клавиши с тем же символом в целевой
    // раскладке (пробел, enter) переадресуются как раньше; для остальных знак
    // границы печатается синтетически при Applied, физический press не
    // переадресуется, а его release помечается глотаемым.
    let mut forward_boundary_key = true;
    let mut emit_boundary_after_apply: Option<char> = None;
    if !state.passive_capture {
        let forwarded_char =
            myswitcher_platform::key_to_char(target_layout.clone(), boundary_key, false, false);
        if forwarded_char != Some(ch) {
            forward_boundary_key = false;
            emit_boundary_after_apply = Some(ch);
        }
    }
    // физический Shift, переадресованный в grab-режиме
    // до этой границы, остаётся зажатым на uinput. Без отпускания синтетический
    // перенабор/знак границы идёт под чужим Shift (регистр/пунктуация), а
    // синтетический shift-up на одном кейстроке снимает физический Shift.
    // Отпускаем зажатые физические Shift до инъекции и возвращаем их после неё,
    // если пользователь всё ещё держит клавишу (симметрично её будущему release).
    let mut released_shifts: Vec<Key> = Vec::new();
    if !state.passive_capture {
        for (key, held) in [
            (
                Key::KEY_LEFTSHIFT,
                state.modifiers.left_shift || state.held_keys.is_held(Key::KEY_LEFTSHIFT),
            ),
            (
                Key::KEY_RIGHTSHIFT,
                state.modifiers.right_shift || state.held_keys.is_held(Key::KEY_RIGHTSHIFT),
            ),
        ] {
            if held {
                injector.emit_key_release(key)?;
                released_shifts.push(key);
            }
        }
    }
    // L3: авто-путь — контекст trace-лога выводится из RacePolicy::Defer.
    let replace_result = replace_last_token(ReplaceParams {
        injector,
        layout_controller,
        original_token: &token,
        boundary: replace_boundary,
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
        // L3: ждать отпускания синтезируемых клавиш только в passive-режиме;
        // grab-режим не блокируется.
        physical_held_keys: if state.passive_capture {
            Some(&state.held_keys)
        } else {
            None
        },
    });
    // Исход инъекции — единственный источник правды для статистики:
    // Applied пишет её (record_applied ниже), остальные ничего.
    let outcome = outcome_from_replace_result(&replace_result);
    match outcome {
        ReplacementOutcome::Suppressed => {
            // F15: исход применяется в общем коммите события.
            commit.outcome = EventOutcomeCommit::Suppressed;
            // K1 (честный исход): инъекция подавлена suppress-окном —
            // ничего не введено. Ни звука, ни уведомления, ни
            // remember_auto_correction, ни обновления active_layout —
            // замены на экране нет.
            warn!("auto-replacement (word_len={}) not performed: injection suppressed", decided_word.chars().count());
        }
        ReplacementOutcome::Raced => {
            commit.outcome = EventOutcomeCommit::Raced;
            // K6 (b): в окне между решением и инъекцией пришёл новый
            // ввод — инъекция не выполнялась вовсе, side-эффектов нет.
            // Токен-буфер пуст (take_token), продолжающийся набор
            // начнётся с чистого буфера; замена повторится на
            // следующей границе, когда решение примется заново.
            warn!("auto-replacement (word_len={}) deferred: typing raced the injection window", decided_word.chars().count());
        }
        ReplacementOutcome::Failed => {
            record_failed_boundary_replacement(
                app,
                layout_controller,
                state,
                replace_result,
                commit,
            );
        }
        ReplacementOutcome::Applied => {
            // T3 (a): после switch_to кэш раскладки = целевая; она
            // подтверждена реальными опросами verify-петли
            // (switch_layout_verified). Статистика и active_layout
            // пишутся только здесь — по факту применённой замены.
            state.refresh_layout_cache(target_layout.clone());
            // печатаем знак границы под целевой раскладкой,
            // пока замена ещё «горячая» (раскладка подтверждена, suppress-окно
            // только что отыгралось). Если знак нельзя синтезировать, откат
            // к прежнему поведению: пересылаем «сырую» клавишу.
            if let Some(boundary_ch) = emit_boundary_after_apply {
                match myswitcher_platform::char_to_keystroke(
                    target_layout.clone(),
                    boundary_ch,
                    effective_injection_caps_lock(state),
                ) {
                    Some(stroke) => {
                        // Review fix: ошибка эмиссии границы не должна ранним
                        // `?` пропускать mark_consumed/restore_token_buffer/commit
                        // Applied — замена слова уже применена на экране.
                        if let Err(error) = injector.emit_keystrokes(&[stroke]) {
                            warn!(
                                "boundary character {boundary_ch:?} could not be emitted under the target layout: {error:#}; word replacement stays applied"
                            );
                        }
                    }
                    None => {
                        warn!(
                            "boundary character {boundary_ch:?} is not emittable under the target layout; forwarding the raw boundary key"
                        );
                        forward_boundary_key = true;
                    }
                }
            }
            if !forward_boundary_key {
                // Release физической клавиши границы придёт отдельным событием:
                // без глотания он уйдёт в приложение без парного press'а.
                state.mark_consumed_releases([boundary_key]);
            }
            // F15: запись Applied (статистика/active_layout/звук) и
            // remember_auto_correction — в общем коммите события (decision
            // перемещается без clone(), клон уносил explanation).
            commit.outcome = EventOutcomeCommit::BoundaryApplied {
                decision,
                target_layout: target_layout.clone(),
                remember_word: decided_word,
            };
            // L2: Applied — на экране replacement (без границы),
            // раскладка целевая.
            completed_record = Some(CompletedWord {
                on_screen: replacement.clone(),
                token_layout: target_layout,
                boundary: Some(ch),
            });
        }
        ReplacementOutcome::Deferred => {
            // F15: record_deferred — no-op, мьютекс DaemonApp не берётся.
            // L3: HeldKeysTimeout (физическая клавиша так и не отпущена за
            // таймаут) — замена возвращается в отложенное ожидание до тишины:
            // на тике простоя она повторится с bounded retries либо будет
            // отменена новым вводом. Никаких Applied-побочек (статистика,
            // active_layout, звук, обучение) здесь нет.
            warn!(
                "auto-replacement (word_len={}) deferred: physical keys still held",
                decided_word.chars().count()
            );
            state.completed_word = None;
            state.pending_replacement = Some(DeferredReplacement {
                original_token: token.clone(),
                boundary: ch,
                word: decided_word,
                replacement: replacement.clone(),
                target_layout: target_layout.clone(),
                timings,
                decision,
                retries: 0,
            });
            completed_record = None;
        }
        ReplacementOutcome::Cancelled => {
            // F15: record_cancelled — no-op, мьютекс DaemonApp не берётся.
        }
    }

    // Возвращаем физически удерживаемые Shift после инъекции: пользователь
    // всё ещё держит клавишу, её будущий release переадресуется как обычно.
    for key in released_shifts {
        let still_held = match key {
            Key::KEY_LEFTSHIFT => {
                state.modifiers.left_shift || state.held_keys.is_held(Key::KEY_LEFTSHIFT)
            }
            Key::KEY_RIGHTSHIFT => {
                state.modifiers.right_shift || state.held_keys.is_held(Key::KEY_RIGHTSHIFT)
            }
            _ => false,
        };
        if still_held {
            if let Err(error) = injector.emit_key_press(key) {
                warn!("failed to restore held modifier {key:?} after boundary replacement: {error:#}");
            }
        }
    }

    // L2: restore_token_buffer вызывает clear_token, сбрасывающий запись —
    // поэтому новая запись ставится ПОСЛЕ возврата буфера.
    state.restore_token_buffer(token);
    state.completed_word = completed_record;
    Ok(forward_boundary_key)
}

/// Фаза восстановления после сорвавшейся инъекции на границе: статистика
/// Failed и запись last_error (с учётом исчерпания verify-опроса) собираются
/// в [`EventCommit::Failed`] и применяются одним коммитом (F15, порядок
/// record_failed → last_error сохранён), затем делается resync раскладки.
fn record_failed_boundary_replacement(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    state: &mut RuntimeState,
    replace_result: Result<()>,
    commit: &mut EventCommit,
) {
    let error = replace_result.expect_err("Failed outcome must carry the injection error");
    let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
    commit.outcome = EventOutcomeCommit::Failed {
        message: error.to_string(),
        verify_exhausted,
    };
    resync_layout_after_failed_injection(state, layout_controller, app, "boundary");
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
            convert_prepared_selection(
                app,
                layout_controller,
                injector,
                state,
                &selection,
                selected_text::SelectionConversionStrategy::Engine,
                &selected_text::PlatformPrimarySelectionStore,
                false,
                &selected_text::PlatformPasteClipboard,
            )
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
            // Ошибка чтения раскладки: свитч вслепую не делаем — только
            // отчёт в last_error (layout:), действие не выполняется.
            let next_layout = match layout_controller.current_layout() {
                Ok(layout) => layout.opposite(),
                Err(error) => {
                    let layout_error =
                        LayoutError::new(layout_controller.backend_name(), &error);
                    note_layout_error(app, &layout_error);
                    return Ok(());
                }
            };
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

/// Wave A3: маршрут DoubleShift по выделению (чистая функция для тестов).
/// Watcher ext-data-control авторитетен, когда доступен (`Some(_)`):
/// непустой токен/completed_word имеет приоритет (word), иначе presence
/// primary selection ведёт в selection-путь, если выделение не израсходовано
/// предыдущей конверсией (`selection_consumed`). Без watcher (`None`)
/// остаётся gesture-гейт свежести (тоже one-shot по consumed). Флаг
/// `doubleshift_selection=false` выключает selection-путь целиком.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleShiftSelectionRoute {
    Word,
    WatcherSelection,
    GestureSelection,
    /// Свежий жест выделения при доступном watcher'е, но без свежего primary
    /// offer (например Ctrl+A в Firefox): read primary запрещён, вызывающий
    /// код пробует guarded Ctrl+C fallback или безопасный no-op.
    FallbackSelection,
}

/// L3: свежесть primary offer — offer не старше `SELECTION_FRESHNESS_WINDOW`
/// (5 с) и не из будущего. Initial/reconnect timestamp равен `None`.
fn primary_offer_is_fresh(
    primary_offer_at: Option<Instant>,
    now: Instant,
    window: Duration,
) -> bool {
    match primary_offer_at {
        Some(at) => at <= now && now.duration_since(at) < window,
        None => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn doubleshift_selection_route(
    token_active: bool,
    primary_present: Option<bool>,
    gesture_active: bool,
    gesture_marker: Option<Instant>,
    primary_offer_at: Option<Instant>,
    now: Instant,
    selection_consumed: bool,
    doubleshift_selection: bool,
) -> DoubleShiftSelectionRoute {
    if !doubleshift_selection {
        return DoubleShiftSelectionRoute::Word;
    }
    match primary_present {
        Some(true) => {
            if token_active || selection_consumed {
                return DoubleShiftSelectionRoute::Word;
            }
            let offer_fresh = primary_offer_is_fresh(
                primary_offer_at,
                now,
                SELECTION_FRESHNESS_WINDOW,
            );
            let offer_not_before_gesture = match (primary_offer_at, gesture_marker) {
                (Some(offer_at), Some(gesture_at)) => offer_at >= gesture_at,
                (_, None) => true,
                (None, Some(_)) => false,
            };
            if offer_fresh && offer_not_before_gesture {
                DoubleShiftSelectionRoute::WatcherSelection
            } else if gesture_active {
                DoubleShiftSelectionRoute::FallbackSelection
            } else {
                DoubleShiftSelectionRoute::Word
            }
        }
        Some(false) => DoubleShiftSelectionRoute::Word,
        // Legacy gesture fallback (watcher недоступен): свежий жест
        // выделения приоритетнее токена, как до Wave A3; consumed — one-shot.
        None if gesture_active && !selection_consumed => {
            DoubleShiftSelectionRoute::GestureSelection
        }
        None => DoubleShiftSelectionRoute::Word,
    }
}

/// Wave A3.1: debounce повторного «взведения» selection после конвертации.
/// Слишком быстрый новый primary offer (например, дребезг приложения в ответ
/// на нашу вставку) не должен снова разрешать selection-путь; новое
/// человеческое выделение приходит позже этого окна.
const SELECTION_WATCHER_REARM_DEBOUNCE: Duration = Duration::from_millis(250);

/// Чистая проверка: можно ли снова взвести selection-путь по новому
/// primary offer после `consumed_at` (debounce). Без отметки времени —
/// можно (страховка для ручных/тестовых состояний).
fn selection_rearm_allowed(
    consumed_at: Option<Instant>,
    now: Instant,
    debounce: Duration,
) -> bool {
    match consumed_at {
        Some(at) => now.saturating_duration_since(at) >= debounce,
        None => true,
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

/// L3: guarded Ctrl+C fallback для свежего жеста выделения без свежего
/// primary offer (Ctrl+A в Firefox и т.п.). Короткая ограниченная пауза на
/// обработку Ctrl+C приложением перед чтением CLIPBOARD.
const CTRL_C_CAPTURE_SETTLE_DELAY: Duration = Duration::from_millis(80);

/// L3: чистый guard активного окна для Ctrl+C fallback. Терминалы,
/// password-поля, неизвестные поля и отсутствующий контекст запрещают
/// инъекцию Ctrl+C (безопасный no-op).
fn ctrl_c_fallback_field_kind_allowed(kind: FieldKind) -> bool {
    matches!(kind, FieldKind::Normal | FieldKind::Search | FieldKind::CodeEditor)
}

fn ctrl_c_fallback_allowed(window: Option<&ActiveWindowContext>) -> bool {
    window.is_some_and(|context| ctrl_c_fallback_field_kind_allowed(context.field_kind))
}

/// Шов CLIPBOARD для guarded Ctrl+C fallback: production — реальный
/// backend (`get_clipboard_backend()`), тесты — детерминированный fake.
trait SelectionFallbackClipboard {
    fn read_clipboard(&mut self) -> ClipboardResult<String>;
    fn write_clipboard(&mut self, text: &str) -> ClipboardResult<()>;
}

struct PlatformSelectionFallbackClipboard(ClipboardBackend);

impl SelectionFallbackClipboard for PlatformSelectionFallbackClipboard {
    fn read_clipboard(&mut self) -> ClipboardResult<String> {
        watchdog::run_with_bounded_progress(
            Duration::from_millis(DEFAULT_SELECTION_TIMEOUT_MS + 100),
            || self.0.get_clipboard(DEFAULT_SELECTION_TIMEOUT_MS),
        )
    }

    fn write_clipboard(&mut self, text: &str) -> ClipboardResult<()> {
        // Write helpers (`xclip`/`xsel`/`wl-copy`) are bounded at 600 ms and
        // can legitimately exceed the 500 ms grab-stall threshold on a slow
        // command; advance the heartbeat while that bounded call is pending.
        watchdog::run_with_bounded_progress(
            Duration::from_millis(DEFAULT_SELECTION_TIMEOUT_MS + 200),
            || self.0.set_clipboard(text),
        )
    }
}

/// L3: адаптер paste-пути для Ctrl+C fallback. К моменту конвертации
/// CLIPBOARD содержит захваченный Ctrl+C текст, поэтому обычный `stage`
/// сохранил бы его как backup. Явно передаём исходный backup и запоминаем,
/// взял ли paste-путь буфер под владение: при успешном `stage` восстановление
/// backup (после задержки) выполняет `restore`, а при no-op/недоступном stage
/// fallback сам возвращает исходный backup.
struct FallbackBackupPasteClipboard<'a> {
    inner: &'a dyn selected_text::PasteClipboard,
    backup: Option<String>,
    staged: std::cell::Cell<bool>,
}

impl<'a> FallbackBackupPasteClipboard<'a> {
    fn new(inner: &'a dyn selected_text::PasteClipboard, backup: String) -> Self {
        Self {
            inner,
            backup: (!backup.is_empty()).then_some(backup),
            staged: std::cell::Cell::new(false),
        }
    }

    fn took_ownership(&self) -> bool {
        self.staged.get()
    }
}

impl selected_text::PasteClipboard for FallbackBackupPasteClipboard<'_> {
    fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
        let result = self
            .inner
            .stage_with_backup(replacement, self.backup.clone());
        if result.is_ok() {
            self.staged.set(true);
        }
        result
    }

    fn restore(&self, saved: Option<String>, our_replacement: &str) {
        self.inner.restore(saved, our_replacement);
    }
}

/// L3: Ctrl+C через существующий инжектор (Ctrl down → C click → Ctrl up);
/// отпускание Ctrl выполняется при любом исходе клика.
fn inject_ctrl_c_capture(injector: &mut dyn Injector) -> Result<()> {
    injector.emit_key_press(Key::KEY_LEFTCTRL)?;
    let click_result = injector.emit_key_click(Key::KEY_C);
    let release_result = injector.emit_key_release(Key::KEY_LEFTCTRL);
    click_result.and(release_result)
}

/// L3: guarded Ctrl+C fallback (production wrapper): резолвит CLIPBOARD
/// backend один раз на попытку; без backend — безопасный no-op.
#[allow(clippy::too_many_arguments)]
fn run_ctrl_c_selection_fallback(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    window: Option<&ActiveWindowContext>,
    selection_pure_relayout: bool,
) -> Result<()> {
    let mut platform = get_clipboard_backend().map(PlatformSelectionFallbackClipboard);
    let clipboard = platform
        .as_mut()
        .map(|clipboard| clipboard as &mut dyn SelectionFallbackClipboard);
    run_ctrl_c_selection_fallback_inner(
        app,
        layout_controller,
        injector,
        state,
        window,
        clipboard,
        &selected_text::PlatformPasteClipboard,
        CTRL_C_CAPTURE_SETTLE_DELAY,
        selection_pure_relayout,
    )
}

/// L3: guarded Ctrl+C capture с self-check: backup CLIPBOARD → Ctrl+C →
/// bounded-пауза → чтение CLIPBOARD; новым считается только непустой текст,
/// отличный от backup. Иначе backup восстанавливается (если нужно) и
/// выполняется безопасный no-op — старый/неизменившийся буфер никогда не
/// конвертируется. На любой попытке (включая отказ guard'а/no-op) токен и
/// gesture-маркер очищаются, selection помечается consumed, чтобы повторный
/// DoubleShift не зациклился. Текст пользователя не логируется.
#[allow(clippy::too_many_arguments)]
fn run_ctrl_c_selection_fallback_inner(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    window: Option<&ActiveWindowContext>,
    clipboard: Option<&mut dyn SelectionFallbackClipboard>,
    paste_clipboard: &dyn selected_text::PasteClipboard,
    settle_delay: Duration,
    selection_pure_relayout: bool,
) -> Result<()> {
    state.clear_token();
    state.mouse_drag_end = None;
    state.mark_selection_consumed(Instant::now());

    if !ctrl_c_fallback_allowed(window) {
        let reason = match window {
            None => "no active window context",
            Some(context) => match context.field_kind {
                FieldKind::Normal | FieldKind::Search | FieldKind::CodeEditor => {
                    "unexpected allowed kind"
                }
                FieldKind::Terminal => "terminal window",
                FieldKind::Password => "password field",
                FieldKind::Unknown => "unknown field kind",
            },
        };
        info!("DoubleShift: Ctrl+C selection fallback refused ({reason}); safe no-op");
        return Ok(());
    }

    let Some(clipboard) = clipboard else {
        info!("DoubleShift: Ctrl+C selection fallback unavailable (clipboard backend missing); safe no-op");
        return Ok(());
    };

    let backup = match clipboard.read_clipboard() {
        Ok(text) => text,
        Err(error) => {
            info!(
                "DoubleShift: Ctrl+C selection fallback could not read CLIPBOARD ({error}); safe no-op"
            );
            return Ok(());
        }
    };

    if let Err(error) = inject_ctrl_c_capture(injector) {
        info!(
            "DoubleShift: Ctrl+C selection fallback injection failed ({error}); safe no-op"
        );
        clipboard.write_clipboard(&backup)?;
        return Ok(());
    }

    if !settle_delay.is_zero() {
        watchdog::sleep_with_progress(settle_delay);
    }

    match clipboard.read_clipboard() {
        Ok(captured) if !captured.is_empty() && captured != backup => {
            info!("DoubleShift: Ctrl+C selection fallback captured selected text");
            // Не предвосстанавливаем backup перед paste-путём: адаптер
            // передаёт исходный backup явно, поэтому stage не примет
            // захваченный Ctrl+C текст за сохранённый буфер, а restore после
            // вставки вернёт именно backup (один раз, с прежней задержкой).
            let backup_paste =
                FallbackBackupPasteClipboard::new(paste_clipboard, backup.clone());
            let conversion_result = convert_prepared_selection(
                app,
                layout_controller,
                injector,
                state,
                &captured,
                selected_text::SelectionConversionStrategy::for_doubleshift(
                    selection_pure_relayout,
                ),
                &selected_text::NoopPrimarySelectionStore,
                true,
                &backup_paste,
            );
            if !backup_paste.took_ownership() {
                // No-op замены или недоступный stage: paste-путь не взял
                // буфер под владение, поэтому backup восстанавливаем здесь
                // (ошибку восстановления пробрасываем, а не глотаем).
                clipboard.write_clipboard(&backup)?;
            }
            conversion_result?;
        }
        Ok(captured) => {
            if captured != backup {
                clipboard.write_clipboard(&backup)?;
            }
            info!(
                "DoubleShift: Ctrl+C selection fallback captured no new clipboard text; safe no-op"
            );
        }
        Err(error) => {
            info!(
                "DoubleShift: Ctrl+C selection fallback could not read CLIPBOARD after Ctrl+C ({error}); safe no-op"
            );
            clipboard.write_clipboard(&backup)?;
        }
    }
    Ok(())
}

/// K12 (a): окно активности выделения. Primary selection в системе хранится
/// вечно после любого выделения, поэтому сам по себе непустой selection
/// ничего не говорит о жесте DoubleShift — он может быть недельной давности.
/// Выделение считается активным только если завершение жеста выделения
/// (drag/двойной клик ЛКМ либо клавиатурное расширение Shift+навигация или
/// Ctrl+A) — самое свежее из трекинговых событий ввода и прошло меньше
/// этого окна с его момента.
/// 2 с — слишком тесно, жест не успевал за
/// выделением («то работает, то нет»); 5 с даёт запас, а любое набранное
/// после выделения нажатие буквы гасит маркер немедленно.
const SELECTION_FRESHNESS_WINDOW: Duration = Duration::from_secs(5);

/// X5: окно между двумя кликами ЛКМ, внутри которого второй клик считается
/// двойным (выделяет слово) и ставит маркер свежести выделения.
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(600);

/// L3 (дублирующие узлы event4 Mouse + event5 Touchpad): окно, в котором
/// повторное отпускание той же кнопки сразу после уже сопоставленного release
/// считается дублем второго узла и игнорируется (не закрывает пару двойного
/// клика). Новые press после release этим окном не подавляются.
const DUPLICATE_RELEASE_WINDOW: Duration = Duration::from_millis(50);

/// X5: чистый трекер жеста выделения по событиям мыши. Маркер свежести
/// ([`RuntimeState::note_mouse_drag_end`]) ставится когда отпускание
/// возвращает `true`: drag ЛКМ (кнопка зажата + было движение) или второй
/// клик ЛКМ в пределах [`DOUBLE_CLICK_WINDOW`] после первого. Обычный клик
/// (установка каретки) маркера не даёт — иначе любой прежний selection из
/// вечного primary подхватывался бы жестом DoubleShift. L3: маркер также
/// ставит явное клавиатурное расширение выделения (см.
/// [`is_selection_extension_key`]) — это не mouse-жест и трекер его не видит.
#[derive(Debug)]
struct SelectionGestureTracker {
    held: Option<MouseButton>,
    moved: bool,
    last_click_end: Option<(MouseButton, Instant)>,
    /// L3: последнее сопоставленное отпускание — для распознавания дубля
    /// release того же узла (event4/event5) в пределах
    /// [`DUPLICATE_RELEASE_WINDOW`].
    last_matched_release: Option<(MouseButton, Instant)>,
}

impl SelectionGestureTracker {
    /// Возвращает `false`, если press — дубль той же кнопки от второго узла,
    /// пока кнопка уже зажата (не сбрасывает накопленное движение жеста).
    /// Press после завершённого release всегда начинает новый клик.
    fn on_press(&mut self, button: MouseButton) -> bool {
        if self.is_held(button) {
            return false;
        }
        self.held = Some(button);
        self.moved = false;
        self.last_matched_release = None;
        true
    }

    fn is_held(&self, button: MouseButton) -> bool {
        self.held == Some(button)
    }

    fn on_motion(&mut self) {
        if self.held.is_some() {
            self.moved = true;
        }
    }

    fn on_release(&mut self, button: MouseButton, now: Instant) -> bool {
        // Отпускание сопоставлено зажатию той же кнопки; иначе событие
        // чужое (старт демона посреди drag'а, перепутанный порядок кнопок,
        // дубль второго узла) и движение всё ещё зажатой кнопки не
        // списывается.
        let matched = self.held == Some(button);
        if !matched {
            // L3: повторное отпускание той же кнопки сразу после matched
            // release — дубль узла event4/event5. Игнорируем его, не трогая
            // last_click_end (иначе дубль ломает пару двойного клика) и не
            // мутируя moved.
            if matches!(
                self.last_matched_release,
                Some((last_button, last_time))
                    if last_button == button
                        && now.saturating_duration_since(last_time) <= DUPLICATE_RELEASE_WINDOW
            ) {
                return false;
            }
            // Непарное отпускание кликом не является: жеста нет, и
            // незавершённую пару двойного клика оно закрывает; чужое
            // отпускание также сбрасывает окно дедупликации.
            self.last_matched_release = None;
            self.last_click_end = None;
            return false;
        }
        self.held = None;
        self.last_matched_release = Some((button, now));
        let moved = std::mem::take(&mut self.moved);
        let dragged = moved;
        let plain_click = !moved;
        let prev_left_recent = matches!(
            self.last_click_end,
            Some((MouseButton::Left, prev))
                if now.saturating_duration_since(prev) < DOUBLE_CLICK_WINDOW
        );
        // Пара к двойному клику — только настоящий простой клик ЛКМ. Конец
        // drag'а и непарное отпускание пару не открывают: иначе «drag, затем
        // клик в пределах окна» считался бы двойным кликом и ставил маркер
        // после самого обычного клика — того, который X5 исключает.
        self.last_click_end =
            (plain_click && button == MouseButton::Left).then_some((button, now));
        button == MouseButton::Left && (dragged || prev_left_recent)
    }
}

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

/// L3: клавиша явного клавиатурного расширения выделения при зажатом
/// Shift (стрелки/Home/End/PageUp/PageDown, включая Ctrl+Shift+стрелки) либо
/// Ctrl+A без Alt. Проверяется по состоянию модификаторов до их update.
fn is_selection_extension_key(key: Key, modifiers: &ModifierState) -> bool {
    let shift_navigation = modifiers.shift()
        && matches!(
            key,
            Key::KEY_LEFT
                | Key::KEY_RIGHT
                | Key::KEY_UP
                | Key::KEY_DOWN
                | Key::KEY_HOME
                | Key::KEY_END
                | Key::KEY_PAGEUP
                | Key::KEY_PAGEDOWN
        );
    let ctrl_select_all = modifiers.ctrl && !modifiers.alt && key == Key::KEY_A;
    shift_navigation || ctrl_select_all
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
#[allow(clippy::too_many_arguments)]
fn convert_prepared_selection(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    selection: &str,
    strategy: selected_text::SelectionConversionStrategy,
    primary_store: &dyn selected_text::PrimarySelectionStore,
    consume_selection: bool,
    clipboard: &dyn selected_text::PasteClipboard,
) -> Result<()> {
    // T4.2: контекст активного окна для профиля таймингов. Токена
    // (и state.token_window) при конвертации выделения может не быть,
    // а selection-путь использует для решения то же окно.
    // Захват выполняется здесь — вне мьютекса DaemonApp (T3 (b)).
    let window = capture_active_window_context();

    // Wave A3.1: DoubleShift-попытка по выделению одноразовая — даже если
    // чтение/решение/инъекция не удались или замена совпала с текстом,
    // выделение считается израсходованным до нового выбора пользователя.
    // Хоткей/IPC ConvertSelection (consume_selection=false) не гейтятся.
    if consume_selection {
        state.mark_selection_consumed(Instant::now());
    }

    // L2: конвертация по выделению инвалидирует запись завершённого слова.
    state.completed_word = None;

    // K6 (b)/M7: базовая линия гейта гонки в момент принятия решения (до
    // decide_selected_text). Из неё исключены press'ы, уже засчитанные
    // ридерами, но ещё не потреблённые бэкенд-циклом (хвост текущего батча
    // за жестом / батчи в канале — state.unread_presses()): дельта до этой
    // линии видит и уже стоящий в очереди ввод, и press'ы, пришедшие в окне
    // решения→инъекции (stage/switch/paste), блокируя Ctrl+V поверх чужого
    // ввода.
    // Счётчик читается ДО unread_presses(): press, пришедший между двумя
    // чтениями, может только занизить базовую линию (увеличить дельту), но
    // не спрятать гонку.
    let physical_at_decision = state.physical_press_counter.load(Ordering::Acquire);
    let unread_at_decision = state.unread_presses();
    let press_counter_at_decision = physical_at_decision.saturating_sub(unread_at_decision);

    // Фаза 2: решение движка и тайминги профиля окна — быстрые
    // in-memory шаги под локом.
    let (planned, timings) = {
        let mut guard = app.lock();
        let timings = SwitchTimings::for_window(&guard.config, window.as_ref());
        let planned = selected_text::decide_selected_text_with_strategy(
            &mut guard,
            selection,
            window,
            strategy,
        );
        (planned, timings)
    };

    if planned.replacement == selection {
        info!(
            selection_len = selection.chars().count(),
            strategy = strategy.as_str(),
            target_layout = planned.target_layout.as_code(),
            "selected text conversion no-op: replacement equals selection"
        );
    }

    // Фаза 3 (M6): запись primary selection переехала в ветку Applied ниже —
    // пока исход не подтверждён, выделение пользователя не трогается
    // (раньше Suppressed/Failed оставляли replacement в primary). CLIPBOARD
    // остаётся во владении paste-пути замены (K12a): тот сохраняет старый
    // текст, записывает replacement и восстанавливает старое после вставки —
    // его стейджинг ДО инжекции обязателен, приложение вставляет из него.

    if planned.replacement != selection {
        // K12a: paste-путь работает через переданный clipboard-шов
        // (production — [`selected_text::PlatformPasteClipboard`], тесты —
        // детерминированный фейк); недоступный буфер — fallback на
        // посимвольную инжекцию внутри replace_selected_text.
        let replace_result = replace_selected_text_with_strategy(
            injector,
            layout_controller,
            &planned.replacement,
            planned.target_layout.clone(),
            // K12c: LED-факт CapsLock приоритетнее tracked-модели.
            effective_injection_caps_lock(state),
            &state.suppressor,
            timings,
            &state.physical_press_counter,
            press_counter_at_decision,
            clipboard,
            strategy,
        );
        let outcome = outcome_from_replace_result(&replace_result);
        match outcome {
            ReplacementOutcome::Suppressed => {
                app.lock().record_suppressed();
                // K1 (честный исход): инъекция подавлена — текст
                // не заменён, ошибки в last_error не пишем.
                warn!("selected text replacement not performed: injection suppressed");
            }
            ReplacementOutcome::Raced => {
                app.lock().record_raced();
                warn!("selected text replacement not performed: typing raced the injection window");
            }
            ReplacementOutcome::Deferred => app.lock().record_deferred(),
            ReplacementOutcome::Cancelled => app.lock().record_cancelled(),
            ReplacementOutcome::Failed => {
                let error =
                    replace_result.expect_err("Failed outcome must carry the injection error");
                app.lock().record_failed();
                warn!("Failed to inject selected text replacement: {}", error);
                let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                {
                    let mut guard = app.lock();
                    guard.last_error = Some(format!("Selected text injection failed: {}", error));
                    if verify_exhausted {
                        guard.stats.record_backend_failure();
                    }
                }
                // M18: как на прочих путях — свитч мог приземлиться при
                // исчерпанном verify; кэш подтверждается re-poll'ом.
                resync_layout_after_failed_injection(
                    state,
                    layout_controller,
                    app,
                    "selected text",
                );
            }
            ReplacementOutcome::Applied => {
                // M6: primary пишется ТОЛЬКО после подтверждённого применения
                // — инъекция уже на экране, выделение законно переносится на
                // replacement. Wave A3.1: DoubleShift использует Noop-шов
                // (без записи primary — иначе наш фоновый `wl-copy --primary`
                // создаёт новый offer и selection-путь реактивируется);
                // IPC/хоткей ConvertSelection передают Platform-шов и
                // сохраняют прежнюю семантику T3. Запись — внешний
                // подпроцесс, вынесенный в отдельный поток (паттерн
                // clipboard-restore); исход (`SelectionBufferOutcome`)
                // собирается/логируется. Ошибка записи попадает в
                // last_error через commit; исход всё равно Applied (замена на
                // экране есть).
                let buffers = primary_store.store(&planned.replacement);
                if buffers.succeeded() {
                    debug!("selected text stored in primary selection");
                } else {
                    warn!(
                        "selected text primary selection store failed: {}",
                        buffers.describe()
                    );
                }
                let mut guard = app.lock();
                selected_text::commit_selected_text_conversion(
                    &mut guard,
                    selection,
                    &planned.replacement,
                    planned.target_layout.clone(),
                    &planned.decision,
                    Some(&buffers),
                );
                guard.record_applied(&planned.decision, true, &planned.target_layout);
                guard.stats.record_selected_text_conversion();
            }
        }
    } else {
        // M3 (наблюдаемый исход): замена совпала с текстом — на экране
        // ничего не изменилось, инъекции и смены раскладки не было.
        // Честная классификация — наблюдение решения без счётчиков
        // конверсий и без active_layout (раньше здесь писался Applied,
        // хотя применять было нечего).
        let mut guard = app.lock();
        guard.record_decision_observation(&planned.decision);
    }
    Ok(())
}

/// T1B Запись replacement в primary selection уходит в отдельный поток (внешний
/// подпроцесс `xclip`/`xsel`/`wl-copy`): исход `SelectionBufferOutcome`
/// возвращается через канал; при сбое spawn'а или панике потока — честный
/// отказ записи / inline-фолбэк. Тесты, вызывающие
/// [`selected_text::store_selection_text`] напрямую, не затронуты.
pub(crate) fn spawn_selection_store_and_wait(
    replacement: &str,
) -> selected_text::SelectionBufferOutcome {
    let replacement = replacement.to_string();
    let fallback_replacement = replacement.clone();
    let (sender, receiver) = mpsc::channel();
    let spawn = thread::Builder::new()
        .name("selection-store".to_string())
        .spawn(move || {
            let outcome = selected_text::store_selection_text(&replacement);
            let _ = sender.send(outcome);
        });
    match spawn {
        Ok(_handle) => receiver
            .recv()
            .unwrap_or_else(|_| selected_text::SelectionBufferOutcome {
                selection_error: Some(myswitcher_platform::ClipboardError::CommandFailed(
                    "selection store thread disconnected".to_string(),
                )),
            }),
        Err(error) => {
            warn!("failed to spawn selection store thread: {error}");
            selected_text::store_selection_text(&fallback_replacement)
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

    if token.is_empty() {
        // L2: на пустом буфере токена с живой записью завершённого слова
        // жест/хоткей перекладывает записанное слово той же force-механикой.
        let Some(completed) = state.completed_word.clone() else {
            info!("conversion hotkey pressed but token buffer is empty");
            return Ok(());
        };
        return force_relayout_last_word(
            app,
            layout_controller,
            injector,
            state,
            completed.on_screen,
            completed.token_layout,
            ForceRelayoutOrigin::CompletedWord {
                boundary: completed.boundary,
            },
        );
    }

    // L2: ручная конвертация непустого токена инвалидирует прежнюю запись
    // завершённого слова.
    state.completed_word = None;

    let token_layout = state.token_layout.clone();
    force_relayout_last_word(
        app,
        layout_controller,
        injector,
        state,
        token,
        token_layout,
        ForceRelayoutOrigin::TokenBuffer,
    )
}

/// L2: источник ручной force-конвертации последнего слова (DoubleShift/hotkey).
#[derive(Debug, Clone, Copy)]
enum ForceRelayoutOrigin {
    /// Непустой токен-буфер (прежний путь).
    TokenBuffer,
    /// Завершённое слово на экране при пустом буфере (L2); boundary — та же
    /// форма границы, что `ReplaceParams::boundary` (`Option<char>`).
    CompletedWord { boundary: Option<BoundaryInfo> },
}

/// Ручная force-конвертация последнего слова (DoubleShift/hotkey): непустой
/// токен-буфер или (L2) записанное завершённое слово на пустом буфере.
fn force_relayout_last_word(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    token: String,
    token_layout: Layout,
    origin: ForceRelayoutOrigin,
) -> Result<()> {
    let boundary = match origin {
        ForceRelayoutOrigin::TokenBuffer => None,
        ForceRelayoutOrigin::CompletedWord { boundary } => boundary,
    };

    // T1.6 (b), паритет Caramba: завершающий '-' не входит в слово и при
    // ручной конвертации — конвертируется слово, дефис остаётся на экране.
    let (word, hyphen_suffix) = split_trailing_hyphen(&token);
    if word.is_empty() {
        state.clear_token();
        return Ok(());
    }
    // на принудительном пути приклеенная пунктуация
    // снимается ДО решения — force_relayout всегда отвечает Replace, и
    // «целое слово первым» переложило бы запятую в «б» («приветб»).
    // Решается префикс; пунктуация и дефис возвращаются за заменой при
    // инъекции. RU-токен хелпер не трогает («руддщю» → "hello." целиком).
    // Токен из одной пунктуации (",,,") не снимается: префикса нет, и форс
    // перекладывает его целиком, как раньше (",,," → «ббб»).
    let original_word = word;
    let (word, punct_suffix) = match split_trailing_glued_punct(original_word, token_layout.clone())
    {
        (prefix, run)
            if !prefix.is_empty()
                && peel_trailing_glued_punct_for_force(original_word, &token_layout) =>
        {
            (prefix, run)
        }
        _ => (original_word, ""),
    };

    // K6 (b): замер счётчика press'ов до решения (handle_convert_last_word):
    // триггер (тап Shift/хоткей) посчитан ридером раньше и в замер входит.
    // K12 (b): для manual-пути дельта к моменту инъекции замену НЕ отменяет
    // ([`RacePolicy::Proceed`]) — она только логируется в debug; замер
    // сохранён для этого лога.
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);

    // M10: CompletedWord на пустом буфере не имеет token_window (граница его
    // сбросила) — берём текущий контекст активного окна/поля ДО мьютекса, чтобы
    // guard'ы (пароль/терминал/исключения) применялись и к хоткею
    // не-DoubleShift (как capture_active_window_context в selection-пути).
    let context_window = match origin {
        ForceRelayoutOrigin::CompletedWord { .. } => state.capture_current_window_context(),
        ForceRelayoutOrigin::TokenBuffer => state.token_window.clone(),
    };
    let mut guard = app.lock();
    let context = RuntimeState::decision_context_for_window(
        context_window.as_ref(),
        token_layout.clone(),
        true,
    );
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
    let timings = SwitchTimings::for_window(&guard.config, context_window.as_ref());
    match guard.handle_convert_last_word(word, context) {
        Ok(result) => {
            if result.replacement != word {
                info!("manual relayout applied: word_len={} replacement_len={}", word.chars().count(), result.replacement.chars().count());
                // за заменой префикса — приклеенная пунктуация и дефис.
                let replacement = format!("{}{}{}", result.replacement, punct_suffix, hyphen_suffix);
                drop(guard);
                let replace_result = replace_last_token_with_context(
                    ReplaceParams {
                        injector,
                        layout_controller,
                        original_token: &token,
                        boundary,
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
                        // L3: таймаут ожидания зажатых клавиш на manual-пути
                        // логируется warn! и замена продолжается (Proceed).
                        physical_held_keys: if state.passive_capture {
                            Some(&state.held_keys)
                        } else {
                            None
                        },
                    },
                    ReplacementContext::Force,
                );
                let outcome = outcome_from_replace_result(&replace_result);
                match outcome {
                    ReplacementOutcome::Suppressed => {
                        app.lock().record_suppressed();
                        // K1 (честный исход): инъекция подавлена — ничего не
                        // введено, замена не выполнена. Слова-обучение и
                        // уведомления нет; токен сохраняется — попытку можно
                        // повторить.
                        warn!("manual replacement (word_len={}) not performed: injection suppressed", word.chars().count());
                    }
                    ReplacementOutcome::Raced => {
                        app.lock().record_raced();
                        // L2: неизвестное состояние экрана — запись сбрасывается.
                        state.completed_word = None;
                        warn!("manual replacement (word_len={}) not performed: typing raced the injection window", word.chars().count());
                    }
                    ReplacementOutcome::Deferred => app.lock().record_deferred(),
                    ReplacementOutcome::Cancelled => app.lock().record_cancelled(),
                    ReplacementOutcome::Failed => {
                        let error = replace_result
                            .expect_err("Failed outcome must carry the injection error");
                        app.lock().record_failed();
                        warn!("Failed to inject replacement: {}", error);
                        let verify_exhausted =
                            error.downcast_ref::<LayoutVerifyExhausted>().is_some();
                        let mut guard = app.lock();
                        guard.last_error = Some(format!("Injection failed: {}", error));
                        if verify_exhausted {
                            guard.stats.record_backend_failure();
                        }
                                         drop(guard);
                        // M18: как на границе/deferred — свитч мог приземлиться
                        // при исчерпанном verify; кэш подтверждается re-poll'ом.
                        resync_layout_after_failed_injection(
                            state,
                            layout_controller,
                            app,
                            "manual",
                        );
                        // L2: сбой мог оставить экран в неизвестном состоянии.
                        state.completed_word = None;
                    }
                    ReplacementOutcome::Applied => {
                    // T3 (a): после switch_to кэш = подтверждённая целевая
                    // раскладка (verify-петля switch_layout_verified).
                    state.refresh_layout_cache(result.target_layout.clone());
                    let mut guard = app.lock();
                    guard.record_applied(&result.decision, true, &result.target_layout);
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
                    match origin {
                        ForceRelayoutOrigin::TokenBuffer => {
                            // X2: инжектированный текст становится новым токеном —
                            // второй DoubleShift конвертирует его обратно
                            // (ghbdtn → привет → ghbdtn). Контекст окна остаётся
                            // при токене (инвариант capture_window_context: он
                            // живёт, пока токен непуст), иначе toggle-back-решение
                            // теряло app/window/field-контекст и обходило guard'ы
                            // (исключения приложений, профиль таймингов окна).
                            // Кэш выше уже = target_layout, поэтому следующая
                            // буква допишется к новому токену, а не снесёт его
                            // по ложному «layout changed externally mid-token».
                            state.token = replacement.clone();
                            state.token_layout = result.target_layout.clone();
                        }
                        ForceRelayoutOrigin::CompletedWord { boundary } => {
                            // L2: Applied обновляет существующую запись (а не
                            // очищает её) — второй жест перекладывает слово
                            // обратно чистым relayout'ом; буфер токена пуст.
                            state.completed_word = Some(CompletedWord {
                                on_screen: replacement.clone(),
                                token_layout: result.target_layout.clone(),
                                boundary,
                            });
                        }
                    }
                }
            }
            } else {
                guard.record_decision_observation(&result.decision);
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
/// Допущение: семантика одиночного
/// тапа в Caramba не восстановлена. В отличие от ConvertLastWord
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
            "singleshift: word_len={} is identical in {} — nothing to convert",
            token.chars().count(),
            target_layout.as_code()
        );
        return Ok(());
    }

    info!(
        "Singleshift: converting word_len={} replacement_len={} ({} -> {})",
        token.chars().count(),
        replacement.chars().count(),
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
    let replace_result = replace_last_token_with_context(
        ReplaceParams {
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
            // L3: только passive-режим ждёт отпускания; grab не блокируется.
            physical_held_keys: if state.passive_capture {
                Some(&state.held_keys)
            } else {
                None
            },
        },
        ReplacementContext::Manual,
    );
    let outcome = outcome_from_replace_result(&replace_result);
    match outcome {
        ReplacementOutcome::Suppressed => {
            app.lock().record_suppressed();
            // K1 (честный исход): инъекция подавлена — замена не выполнена,
            // активная раскладка не обновляется; токен сохраняется.
            warn!("singleshift replacement not performed: injection suppressed");
        }
        ReplacementOutcome::Raced => {
            app.lock().record_raced();
            // K6 (b): набор продолжился сразу после тапа — инъекция не
            // выполнялась; токен сохранён, жест можно повторить.
            warn!("singleshift replacement not performed: typing raced the injection window");
        }
        ReplacementOutcome::Deferred => app.lock().record_deferred(),
        ReplacementOutcome::Cancelled => app.lock().record_cancelled(),
        ReplacementOutcome::Failed => {
            let error =
                replace_result.expect_err("Failed outcome must carry the injection error");
            app.lock().record_failed();
            warn!("Failed to inject singleshift replacement: {}", error);
            let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
            let mut guard = app.lock();
            guard.last_error = Some(format!("Singleshift injection failed: {}", error));
            if verify_exhausted {
                guard.stats.record_backend_failure();
            }
            drop(guard);
            // M18: как на границе/deferred — свитч мог приземлиться при
            // исчерпанном verify; кэш подтверждается re-poll'ом.
            resync_layout_after_failed_injection(state, layout_controller, app, "singleshift");
        }
        ReplacementOutcome::Applied => {
        // T3 (a): после switch_to кэш = подтверждённая целевая раскладка.
        state.refresh_layout_cache(target_layout.clone());
        let mut guard = app.lock();
        guard.record_applied_singleshift(&target_layout);
        guard.last_error = None;
        state.clear_token();
        }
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
    // B1: effective features читаются из снимка (Arc), без мьютекса
    // DaemonApp на пути опроса жеста.
    let features = state.hotkey_snapshot(app).features;
    let (enabled, window) = (
        features.singleshift,
        Duration::from_millis(features.singleshift_window_ms),
    );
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
    // K6 (b)/M4: замер базовой линии ДО проверки pending_batches — ридеры
    // резервируют батч раньше подсчёта press'ов, поэтому любой press,
    // попавший в базовую линию, гарантирует видимый pending-батч здесь
    // (проверка отложит исполнение), а любой пришедший после линии —
    // выявится дельтой в replace_last_token. Замер после проверки оставлял
    // окно: press в интервале «проверка → замер» входил в линию и был
    // невидим обеим проверкам.
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);
    // В канале ещё стоят батчи — ввод продолжается, ждём тишину.
    if pending_batches.load(Ordering::Acquire) > 0 {
        return Ok(());
    }
    let deferred = state.pending_replacement.take().expect("checked above");

    let replace_result = replace_last_token_with_context(
        ReplaceParams {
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
            // L3: только passive-режим ждёт отпускания; grab не блокируется.
            physical_held_keys: if state.passive_capture {
                Some(&state.held_keys)
            } else {
                None
            },
        },
        ReplacementContext::Auto,
    );
    // D12: Deferred не терминален — подавление/гонка возвращают замену в
    // ожидание (исход Deferred), успех — единственный Applied, прочий сбой —
    // терминальный Failed (pending уже снят, замена не повторится).
    // Нормализация Suppressed/Raced → Deferred слита в одну ветку match:
    // недостижимых arm'ов в исчерпывающем match больше нет.
    match outcome_from_replace_result(&replace_result) {
        ReplacementOutcome::Applied => {
            // T3 (a): после switch_to кэш = подтверждённая целевая раскладка.
            state.refresh_layout_cache(deferred.target_layout.clone());
            // L2: отложенная замена меняет экран — запись завершённого слова
            // инвалидируется (без угадывания состояния экрана).
            state.completed_word = None;
            let mut guard = app.lock();
            guard.record_applied(&deferred.decision, false, &deferred.target_layout);
            guard.last_error = None;
            guard.play_switch_sound();
            // K4: уведомления у авто-замен нет — попап сопровождает только
            // ручные конвертации (execute_hotkey_action).
            state.remember_auto_correction(deferred.word.clone(), deferred.decision);
        }
        ReplacementOutcome::Suppressed
        | ReplacementOutcome::Raced
        | ReplacementOutcome::Deferred => {
            let mut deferred = deferred;
            deferred.retries = deferred.retries.saturating_add(1);
            if deferred.retries >= MAX_DEFERRED_REPLACEMENT_RETRIES {
                // Bounded retries: замена не пере-ставится в третий раз —
                // терминальный Failed вместо вечного re-queue с warn! на
                // каждом тике простоя. Слово можно набрать заново.
                warn!(
                    "deferred replacement postponed {} times; giving up until the word is retyped",
                    deferred.retries
                );
                let mut guard = app.lock();
                guard.record_failed();
                guard.last_error = Some(format!(
                    "deferred replacement postponed {} times; giving up until the word is retyped",
                    MAX_DEFERRED_REPLACEMENT_RETRIES
                ));
            } else {
                app.lock().record_deferred();
                warn!("deferred replacement postponed: injection suppressed or typing raced the window");
                // Suppress-окно истекает само, тишина — исполнит замену на
                // следующем тике; новое событие ввода отменит её (handle_event).
                state.pending_replacement = Some(deferred);
            }
        }
        ReplacementOutcome::Failed => {
            let error = replace_result.expect_err("Failed outcome must carry the injection error");
            app.lock().record_failed();
            let verify_exhausted = error.downcast_ref::<LayoutVerifyExhausted>().is_some();
            {
                let mut guard = app.lock();
                guard.last_error = Some(error.to_string());
                if verify_exhausted {
                    guard.stats.record_backend_failure();
                }
            }
            resync_layout_after_failed_injection(state, layout_controller, app, "deferred");
        }
        ReplacementOutcome::Cancelled => app.lock().record_cancelled(),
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
        // X5: отпускание и drag-motion сами по себе курсор не двигают
        // (motion лишь сопровождает уже зажатое нажатие, которое отмену
        // уже выполнило).
        PlatformInputEvent::MouseRelease { .. }
        | PlatformInputEvent::MouseDragMotion { .. } => false,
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
    // M6/M27: смена активного окна инвалидирует свежесть выделения —
    // primary прежнего окна не должен подхватываться жестом DoubleShift.
    state.mouse_drag_end = None;
    // L3: смена фокуса израсходует прежнее выделение; новый жест/свежий
    // primary offer взводят selection-путь заново.
    state.mark_selection_consumed(Instant::now());
    state.cancel_shift_gestures();
    // K1: отложенная с границы автозамена стирала бы текст уже в НОВОМ окне —
    // смена активного окна отменяет её (терминальный Cancelled: без записи
    // в статистику/active_layout).
    if state.pending_replacement.take().is_some() {
        app.lock().record_cancelled();
    }

    // B1: effective features читаются из снимка (Arc), без мьютекса
    // DaemonApp.
    let switch_to_en = state.hotkey_snapshot(app).features.switch_to_en_on_focus;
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

/// L2: граница завершённого слова — та же форма, что `ReplaceParams::boundary`
/// (`Option<char>`): символ границы, набранный после слова и стираемый вместе
/// с ним при relayout. Непустой force-путь без границы передаёт `None`.
type BoundaryInfo = char;

/// L2: слово, завершённое на границе токена и оставшееся на экране. Позволяет
/// DoubleShift/хоткею последнего слова на ПУСТОМ буфере токена переложить
/// последнее слово (авто-конвейер закрывает токен на границе раньше жеста).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CompletedWord {
    /// Текст слова на экране без символа-границы.
    on_screen: String,
    /// Раскладка, в которой слово сейчас находится на экране.
    token_layout: Layout,
    /// Символ границы после слова (как `ReplaceParams::boundary`).
    boundary: Option<BoundaryInfo>,
}

/// K1: автозамена, отложенная с границы слова. В момент границы за событием
/// уже стояли непрочитанные события ввода — инъекция (backspaces + перенабор)
/// перемешалась бы с набираемым текстом. Исполняется бэкенд-циклом на ближайшей
/// тишине (`execute_deferred_replacement`); любое новое событие ввода (нажатие
/// клавиши, клик) или смена окна отменяет её — курсор мог сместиться.
#[derive(Debug)]
struct DeferredReplacement {
    /// Весь токен как набран: со срезанным дефисом и приклеенной
    /// пунктуацией — область стирания.
    original_token: String,
    /// Граничный символ (участвует в стирании и перенаборе).
    boundary: char,
    /// Решённое слово: без хвостового дефиса и без приклеенной пунктуации
    /// (префикс при peel-решении) — для remember_auto_correction.
    word: String,
    /// Финальная замена: решение + приклеенная пунктуация + возвращённый
    /// дефис, без границы.
    replacement: String,
    target_layout: Layout,
    timings: SwitchTimings,
    /// Решение движка: уходит в remember_auto_correction для false-positive
    /// фидбека по backspace.
    decision: Decision,
    /// Сколько раз замена уже откладывалась (suppressed/raced на тике
    /// тишины): ограничено [`MAX_DEFERRED_REPLACEMENT_RETRIES`], иначе
    /// замена пере-ставилась бы сама на каждый тик простоя вечно.
    retries: u32,
}

/// Максимум откладываний (re-queue) отложенной замены до терминального
/// Failed: подавление/гонка на тишине не должны крутиться бесконечно.
const MAX_DEFERRED_REPLACEMENT_RETRIES: u32 = 2;

fn forward_event(injector: &mut dyn Injector, event: PlatformInputEvent) -> Result<()> {
    match event {
        PlatformInputEvent::KeyPress { key } => injector.emit_key_press(key),
        PlatformInputEvent::KeyRelease { key } => injector.emit_key_release(key),
        PlatformInputEvent::KeyRepeat { key } => {
            // Treat repeat as press+release for forwarding
            injector.emit_key_click(key)
        }
        PlatformInputEvent::MousePress { .. }
        | PlatformInputEvent::MouseRelease { .. }
        | PlatformInputEvent::MouseDragMotion { .. } => {
            // The mouse is never replayed: clicks are consumed as word
            // boundaries in handle_event, which returns should_forward=false;
            // drag motion only feeds the selection-gesture tracker (X5).
            Ok(())
        }
    }
}

/// T5b: mid-word переворот — автоматическая замена, поэтому он обязан
/// уважать те же контекстные гейты, что и авто-граница движка: выключенный
/// auto_switch, опасные поля (терминал/редактор/пароль), исключённые
/// приложения. Иначе midword срабатывал бы в терминале/редакторе в обход
/// `context::unsafe_for_auto` и `ExceptionSet`.
fn midword_context_allowed(app: &Arc<Mutex<DaemonApp>>, state: &RuntimeState) -> bool {
    let guard = app.lock();
    if !guard.auto_switch {
        return false;
    }
    let window = state.token_window.as_ref();
    if window.is_some_and(|context| {
        matches!(
            context.field_kind,
            FieldKind::Terminal | FieldKind::CodeEditor | FieldKind::Password
        )
    }) {
        return false;
    }
    !guard.engine.exceptions.matches_app(
        window.and_then(|context| context.app_name.as_deref()),
        window.and_then(|context| context.window_class.as_deref()),
    )
}

/// T5b (shadow-first): mid-word revision hook. Called from the grab loop only
/// after a fresh physical `KeyPress` has been forwarded successfully
/// (`KeyRepeat` is forwarded as key input but never triggers this hook).
/// Passive mode is untouched; shadow only logs metadata (no token/layout
/// changes and no emission); live revision runs through the existing
/// replacement path and rebases `state.token`/`state.token_layout` only on
/// `Applied`.
fn maybe_run_midword_revision(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    injector: &mut dyn Injector,
    state: &mut RuntimeState,
    event: PlatformInputEvent,
) -> Result<()> {
    if !matches!(event, PlatformInputEvent::KeyPress { .. }) {
        return Ok(());
    }
    // T5b: hook должен срабатывать только на символьных нажатиях,
    // реально удлинивших токен. Backspace/навигация/редактирование,
    // модификаторы и прочие не-символьные клавиши не двигают generation и
    // не запускают ревизию по укороченному/несвязанному токену.
    let Some(key) = event.key() else {
        return Ok(());
    };
    if is_modifier_key(key) || key == Key::KEY_BACKSPACE || is_editing_or_navigation_key(key) {
        return Ok(());
    }
    let features = state.hotkey_snapshot(app).features;
    if !midword::midword_active(state.passive_capture, &features) {
        return Ok(());
    }
    if state.token.is_empty() {
        return Ok(());
    }
    if !midword_context_allowed(app, state) {
        return Ok(());
    }
    let generation = state.midword_guard.on_physical_press();
    let Some(candidate) = midword::prefix_gate(
        &state.token,
        &state.token_layout,
        myswitcher_core::lexicon::has_prefix,
    ) else {
        return Ok(());
    };

    if midword::midword_shadow_only(&features) {
        let (token_len, mapped_len, source_layout, target_layout, generation) =
            midword::shadow_trace_fields(&state.token, &candidate, generation);
        info!(
            token_len,
            mapped_len,
            source_layout,
            target_layout,
            generation,
            "midword shadow candidate; no action taken"
        );
        return Ok(());
    }

    if !midword::midword_emit_enabled(&features) {
        return Ok(());
    }
    if !state.midword_guard.can_attempt() {
        return Ok(());
    }
    state.midword_guard.mark_attempt();

    let source_token = state.token.clone();
    let source_layout = state.token_layout.clone();
    let mapped = candidate.mapped;
    let target_layout = candidate.target_layout;
    let press_counter_at_decision = state.physical_press_counter.load(Ordering::Acquire);
    // App lock is released before the replacement path performs any layout
    // switch/injection; timings snapshot mirrors the existing replacement paths.
    let timings = {
        let guard = app.lock();
        SwitchTimings::for_window(&guard.config, state.token_window.as_ref())
    };

    let replace_result = replace_last_token_with_forwarded_held_key(
        ReplaceParams {
            injector,
            layout_controller,
            original_token: &source_token,
            boundary: None,
            replacement: &mapped,
            target_layout: target_layout.clone(),
            caps_lock: effective_injection_caps_lock(state),
            suppressor: &state.suppressor,
            timings,
            physical_press_counter: &state.physical_press_counter,
            press_counter_at_decision,
            // Automatic synchronous revision: a new press arriving inside the
            // injection window defers the revision (existing race seam).
            race_policy: RacePolicy::Defer,
            physical_held_keys: None,
        },
        ReplacementContext::Auto,
        // Only a forwarded KeyPress leaves the key down on the injector;
        // KeyRepeat is forwarded as a click (press+release).
        match event {
            PlatformInputEvent::KeyPress { key } => Some(key),
            _ => None,
        },
    );
    let outcome = outcome_from_replace_result(&replace_result);
    match outcome {
        ReplacementOutcome::Applied => {
            let token_len = mapped.chars().count();
            state.token = mapped;
            state.token_layout = target_layout.clone();
            state.completed_word = None;
            state.refresh_layout_cache(target_layout.clone());
            // Keep DaemonApp active_layout coherent without recording a word
            // correction, learning entry, or statistics for the revision.
            app.lock().switch_layout_state(target_layout.clone());
            info!(
                token_len,
                source_layout = source_layout.as_code(),
                target_layout = target_layout.as_code(),
                generation = state.midword_guard.generation(),
                "midword revision applied"
            );
        }
        other => {
            let outcome_label = match other {
                ReplacementOutcome::Applied => unreachable!("handled above"),
                ReplacementOutcome::Suppressed => "suppressed",
                ReplacementOutcome::Raced => "raced",
                ReplacementOutcome::Deferred => "deferred",
                ReplacementOutcome::Cancelled => "cancelled",
                ReplacementOutcome::Failed => "failed",
            };
            warn!(
                token_len = source_token.chars().count(),
                source_layout = source_layout.as_code(),
                target_layout = target_layout.as_code(),
                generation = state.midword_guard.generation(),
                outcome = outcome_label,
                "midword revision not applied; keeping source token and restoring source layout"
            );
            restore_midword_source_layout(app, layout_controller, state, &source_layout, timings);
        }
    }
    Ok(())
}

/// T5b: best-effort restore/re-verify of the source layout after a non-applied
/// mid-word revision (e.g. raced/failed after `switch_layout_verified` already
/// switched to the target). The source token/layout stay untouched.
fn restore_midword_source_layout(
    app: &Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    state: &mut RuntimeState,
    source_layout: &Layout,
    timings: SwitchTimings,
) {
    let already_source = matches!(
        layout_controller.current_layout(),
        Ok(layout) if layout == *source_layout
    );
    if already_source {
        return;
    }
    match switch_layout_verified(layout_controller, source_layout, &timings) {
        Ok(()) => {
            state.refresh_layout_cache(source_layout.clone());
            info!(
                source_layout = source_layout.as_code(),
                "midword source layout restored after non-applied revision"
            );
        }
        Err(error) => {
            warn!(
                source_layout = source_layout.as_code(),
                "midword source layout restore failed: {error:#}"
            );
            resync_layout_after_failed_injection(state, layout_controller, app, "midword");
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

/// Review F1: режим degraded-fallback для evdev. Обычный путь —
/// [`evdev_degraded_mode`]; но отказ захвата X4 (noop-контроллер) возникает
/// ровно в случаях, где тот возвращает None (Headless либо бэкенд сессии
/// выключен), и там layout-only поток обязан стартовать всё равно —
/// с тем же Evdev-режимом (фабрика даст noop-контроллер: поток жив, ввод
/// не захватывается, статус показывает degraded/noop). Прочие ошибки без
/// fallback-режима пробрасываются наверх как раньше.
fn evdev_fallback_mode(
    config: &BackendConfig,
    session_type: SessionType,
    capture_refusal: bool,
) -> Option<BackendMode> {
    evdev_degraded_mode(config, session_type)
        .or(if capture_refusal {
            Some(BackendMode::Evdev)
        } else {
            None
        })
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
fn spawn_mouse_readers(
    mice: Vec<InputDevice>,
    queue: EventQueue,
    stop: Arc<AtomicBool>,
    registry: &LiveReaderRegistry,
    shared_mouse_buttons: SharedMouseButtons,
) {
    if mice.is_empty() {
        debug!("no readable mouse devices; click-as-word-boundary is unavailable");
        return;
    }
    info!(
        "passively monitoring {} mouse device(s) for clicks",
        mice.len()
    );
    for input_device in mice {
        let guard = registry.register(&input_device.path);
        spawn_mouse_reader_thread(
            input_device,
            queue.clone(),
            stop.clone(),
            guard,
            shared_mouse_buttons.clone(),
        );
    }
}

/// Q5: recovery-тик пере-enumerate'ит мыши и поднимает пассивные ридеры для
/// путей без живого ридера (мышь отключили/переподключили, ошибка чтения
/// убила тред). Возвращает число новых ридеров.
fn respawn_mouse_readers(
    queue: &EventQueue,
    stop: &Arc<AtomicBool>,
    registry: &LiveReaderRegistry,
    shared_mouse_buttons: SharedMouseButtons,
) -> usize {
    let mice = discover_mouse_devices();
    let to_spawn = readers_to_spawn(mice.iter().map(|device| device.path.as_str()), registry);
    let mut spawned = 0usize;
    for input_device in mice {
        if !to_spawn.contains(&input_device.path) {
            continue;
        }
        let guard = registry.register(&input_device.path);
        spawn_mouse_reader_thread(
            input_device,
            queue.clone(),
            Arc::clone(stop),
            guard,
            shared_mouse_buttons.clone(),
        );
        spawned += 1;
    }
    spawned
}

/// Сводка наблюдаемых устройств для стартового info-лога: вид, путь и имя.
fn format_monitored_devices(keyboards: &[InputDevice], mice: &[InputDevice]) -> String {
    let entries = keyboards
        .iter()
        .map(|device| format!("keyboard {} ({})", device.path, device.name))
        .chain(
            mice.iter()
                .map(|device| format!("mouse {} ({})", device.path, device.name)),
        )
        .collect::<Vec<_>>();
    if entries.is_empty() {
        "(none)".to_string()
    } else {
        entries.join("; ")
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

        // D13: собственное виртуальное устройство отсекается по имени
        // ("MySwitcher Virtual Keyboard" инжектора). Проверка пути на
        // "uinput" была мёртвой: evdev::enumerate() перечисляет только узлы
        // /dev/input/eventN, путь /dev/uinput в него не попадает.
        if lower_name.contains("myswitcher") {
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
    queue: EventQueue,
    stop: Arc<AtomicBool>,
    guard: ReaderGuard,
    shared_mouse_buttons: SharedMouseButtons,
) {
    thread::spawn(move || {
        let _guard = guard;
        // No grab() here on purpose: the mouse is neither captured nor
        // replayed, only observed for clicks.
        run_mouse_reader_loop(input_device, &queue, &stop, shared_mouse_buttons);
    });
}

/// Read events from a mouse device (passively, without grab) until the stop
/// flag is set or reading fails. Button clicks are forwarded, plus X5 drag
/// motion while a button is held ([`MouseDragTracker`]); idle motion, wheel
/// and side buttons are dropped. A dying mouse must never take the
/// backend down, so errors are logged and the thread exits quietly.
fn run_mouse_reader_loop(
    mut input_device: InputDevice,
    queue: &EventQueue,
    stop: &AtomicBool,
    shared_mouse_buttons: SharedMouseButtons,
) {
    info!(
        "monitoring mouse device (passive, no grab): {} ({})",
        input_device.name, input_device.path
    );

    // X5: один трекер на устройство — состояние зажатой кнопки между батчами.
    // L3: кнопки разделяются между узлами одного устройства (сплит-тачпад).
    let mut tracker = MouseDragTracker::with_shared_buttons(shared_mouse_buttons);

    while !stop.load(Ordering::Relaxed) {
        match input_device.device.fetch_events() {
            Ok(events) => {
                let batch: Vec<_> = events.filter_map(|ev| tracker.map(&ev)).collect();
                if batch.is_empty() {
                    continue;
                }

                // K6 (a) + M4: клик мыши в окне инъекции двигает курсор так
                // же, как нажатие клавиши; pending-резерв до подсчёта —
                // инвариант «посчитанный press имеет видимый батч».
                queue.reserve_batch();
                queue.count_presses(&batch);
                if !queue.send_reserved_batch(batch) {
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

/// реестр путей клавиатур с ЖИВЫМИ ридер-тредами (начальными и
/// респавнутыми одинаково). Счётчик на путь: два гарда на один путь держат
/// путь живым, пока не упадёт второй.
#[derive(Clone)]
struct LiveReaderRegistry(Arc<Mutex<HashMap<String, usize>>>);

impl LiveReaderRegistry {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(HashMap::new())))
    }

    fn is_live(&self, path: &str) -> bool {
        self.0.lock().get(path).copied().unwrap_or(0) > 0
    }

    /// Зарегистрировать живой ридер; путь освободится в Drop гарда —
    /// по завершении треда или при панике.
    fn register(&self, path: &str) -> ReaderGuard {
        let mut counts = self.0.lock();
        *counts.entry(path.to_string()).or_insert(0) += 1;
        ReaderGuard {
            registry: Arc::clone(&self.0),
            path: path.to_string(),
        }
    }
}

/// владелец записи реестра; живёт внутри ридер-треда.
struct ReaderGuard {
    registry: Arc<Mutex<HashMap<String, usize>>>,
    path: String,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let mut counts = self.registry.lock();
        if let Some(count) = counts.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.path);
            }
        }
    }
}

/// пути без живого ридера — план респавна без реальных устройств.
fn readers_to_spawn<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    registry: &LiveReaderRegistry,
) -> Vec<String> {
    paths
        .into_iter()
        .filter(|path| !registry.is_live(path))
        .map(str::to_string)
        .collect()
}

/// T5a: регистрация raw fd захваченной клавиатуры в [`GrabRegistry`];
/// снимается при любом выходе ридер-треда (Drop, включая панику), чтобы
/// watchdog не дёргал ioctl по уже закрытому/переиспользованному fd.
struct GrabFdGuard {
    registry: Arc<GrabRegistry>,
    fd: i32,
}

impl Drop for GrabFdGuard {
    fn drop(&mut self) {
        self.registry.unregister_fd(self.fd);
    }
}

fn spawn_reader_thread(
    input_device: InputDevice,
    queue: EventQueue,
    stop: Arc<AtomicBool>,
    grab: bool,
    registry: &LiveReaderRegistry,
    grab_registry: &Arc<GrabRegistry>,
    pre_registered_guard: Option<GrabFdGuard>,
) {
    // регистрация ДО спавна, гард переезжает в тред.
    let guard = registry.register(&input_device.path);
    let grab_registry = Arc::clone(grab_registry);
    thread::spawn(move || {
        let _guard = guard;
        let mut input_device = input_device;
        let mut grab_guard = pre_registered_guard;
        // T5a: если supervisor уже запросил passive (например, до старта
        // этого треда), не берём новый EVIOCGRAB; проверяем sticky-флаг и
        // после успешного grab, чтобы не оставить захват без watchdog'а.
        if grab && !input_device.grabbed && !grab_registry.passive_requested() {
            // Try to grab the device (preflight already grabbed it on the
            // normal startup path; this fallback keeps the old guard).
            if let Err(error) = input_device.device.grab() {
                let _ = queue.send_error(format!(
                    "failed to grab {} ({}): {error}",
                    input_device.name, input_device.path
                ));
                return;
            }

            // Mark as grabbed - Drop will ungrab on any exit (including panic)
            input_device.grabbed = true;
            if grab_registry.passive_requested() {
                let _ = input_device.device.ungrab();
                input_device.grabbed = false;
            } else {
                let fd = input_device.device.as_raw_fd();
                grab_registry.register_fd(fd);
                grab_guard = Some(GrabFdGuard {
                    registry: Arc::clone(&grab_registry),
                    fd,
                });
            }
        }

        run_reader_loop(&mut input_device, grab_guard, &queue, &stop);
    });
}

/// Spawn a reader thread for a device already grabbed by
/// [`DeviceRecovery::respawn_readers`]. Путь освобождает
/// [`ReaderGuard`] в Drop — ручное снятие после цикла больше не нужно.
fn spawn_respawned_reader(
    input_device: InputDevice,
    guard: ReaderGuard,
    grab_fd_guard: Option<GrabFdGuard>,
    queue: EventQueue,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let _guard = guard;
        let mut input_device = input_device;
        run_reader_loop(&mut input_device, grab_fd_guard, &queue, &stop);
    });
}

/// Read events from a device until the stop flag is set or reading fails.
/// In grab mode (`input_device.grabbed`) dropping `input_device` ungrabs the
/// device on any exit; in passive mode the device is only observed.
fn run_reader_loop(
    input_device: &mut InputDevice,
    grab_fd_guard: Option<GrabFdGuard>,
    queue: &EventQueue,
    stop: &AtomicBool,
) {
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

                // K6 (a) + M4: pending-резерв ДО подсчёта press'ов — press,
                // попавший в замер бэкенда, всегда имеет уже видимый
                // pending-батч (иначе обе проверки гонки проходят впустую);
                // бэкенд-цикл замеряет счётчик до решения и перед инъекцией
                // (см. RuntimeState::physical_press_counter). L3: зажатые
                // клавиши обновляются после подсчёта press'ов, но до отправки
                // батча, чтобы ожидание отпускания в бэкенд-цикле видело
                // release без обработки очереди, а race-гейт не проскочил до
                // подсчёта press'ов из этого же батча.
                queue.reserve_batch();
                queue.count_presses(&batch);
                queue.update_held_keys(&batch);
                if !queue.send_reserved_batch(batch) {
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

    // T5a: снять fd-регистрацию ДО закрытия устройства (input_device живёт
    // у вызывающего кода до возврата из этой функции); иначе watchdog мог
    // бы сделать ioctl по уже закрытому/переиспользованному fd.
    drop(grab_fd_guard);
}

/// Device-level recovery for the evdev backend.
///
/// Keeps the channel sender alive so reader threads can be respawned into the
/// running backend loop, and re-enumerates + re-grabs keyboards and passively
/// re-spawns mouse readers whose reader thread has died (device replug, udev
/// permission change, ...).
struct DeviceRecovery {
    config: BackendConfig,
    stop: Arc<AtomicBool>,
    queue: EventQueue,
    /// общий с начальными ридерами реестр живых reader-тредов;
    /// устройства с живым ридером пропускаются при пере-enumeration.
    registry: LiveReaderRegistry,
    /// Q5: реестр живых пассивных мышиных ридеров (отдельный от клавиатур:
    /// combo-устройство делит путь, и общий реестр путал бы их живость).
    mouse_registry: LiveReaderRegistry,
    /// L3: общая маска зажатых кнопок для всех мышиных ридеров (включая
    /// респавнутые) — сплит-тачпад видит кнопку с одного узла, движение с
    /// другого.
    shared_mouse_buttons: SharedMouseButtons,
    /// T5a: реестр grabbed fd + sticky passive-флаг (watchdog/ошибка grab).
    grab_registry: Arc<GrabRegistry>,
}

impl DeviceRecovery {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: BackendConfig,
        stop: Arc<AtomicBool>,
        queue: EventQueue,
        registry: LiveReaderRegistry,
        mouse_registry: LiveReaderRegistry,
        shared_mouse_buttons: SharedMouseButtons,
        grab_registry: Arc<GrabRegistry>,
    ) -> Self {
        Self {
            config,
            stop,
            queue,
            registry,
            mouse_registry,
            shared_mouse_buttons,
            grab_registry,
        }
    }

    /// Re-enumerate keyboard and mouse devices and spawn fresh reader threads
    /// for the devices no live reader holds. Returns the total number of newly
    /// spawned readers of both kinds (0 = every enumerated device is already
    /// being read or absent).
    fn respawn_readers(&self) -> Result<usize> {
        let devices = discover_keyboard_devices(&self.config)?;
        // план — только пути без живого ридера (пассивный режим
        // раньше плодил второй ридер на живую клавиатуру).
        let to_spawn = readers_to_spawn(
            devices.iter().map(|device| device.path.as_str()),
            &self.registry,
        );
        let mut spawned = 0usize;
        // T5a: после passive_requested (watchdog или прошлый сбой grab)
        // recovery больше не пытается захватывать устройства.
        let mut grab_mode =
            self.config.capture_mode == CaptureMode::Grab && !self.grab_registry.passive_requested();

        for mut input_device in devices {
            if !to_spawn.contains(&input_device.path) {
                continue;
            }

            // Grab mode: take the device exclusively here so a device held by
            // a live reader (EVIOCGRAB is exclusive) is skipped instead of
            // failing inside the new thread. Passive mode never grabs.
            if grab_mode {
                match input_device.device.grab() {
                    Ok(()) => input_device.grabbed = true,
                    Err(error) => {
                        // Повторный grab при recovery сорвался после активного
                        // захвата: отпускаем все grabbed fd, переводим бэкенд в
                        // sticky passive и этот сбойный девайс поднимаем
                        // пассивным ридером (ввод системы не блокируется).
                        warn!(
                            "device recovery grab failed for {} ({}): {error}; releasing grabs and switching to passive mode",
                            input_device.name, input_device.path
                        );
                        self.grab_registry.force_ungrab_all();
                        self.grab_registry.request_passive();
                        grab_mode = false;
                    }
                }
            }

            let guard = self.registry.register(&input_device.path);
            let grab_fd_guard = if input_device.grabbed {
                let fd = input_device.device.as_raw_fd();
                self.grab_registry.register_fd(fd);
                Some(GrabFdGuard {
                    registry: Arc::clone(&self.grab_registry),
                    fd,
                })
            } else {
                None
            };
            spawn_respawned_reader(
                input_device,
                guard,
                grab_fd_guard,
                self.queue.clone(),
                self.stop.clone(),
            );
            spawned += 1;
        }

        // Q5: мышиные ридеры тоже пере-enumerate'ятся и респавнятся под
        // своим LiveReaderRegistry-гардом.
        spawned += respawn_mouse_readers(
            &self.queue,
            &self.stop,
            &self.mouse_registry,
            self.shared_mouse_buttons.clone(),
        );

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

/// Срезает у токена ровно один завершающий '-' (паритет Caramba:
/// на последнем символе слова).
/// Возвращает `(слово, срезанный хвост)`: конвертируется слово, а хвост
/// переносится за замену, оставаясь на экране.
fn split_trailing_hyphen(token: &str) -> (&str, &str) {
    match token.strip_suffix('-') {
        Some(word) => (word, "-"),
        None => (token, ""),
    }
}

/// срезает МАКСИМАЛЬНЫЙ завершающий отрезок приклеенной пунктуации
/// (`,`, `.`, `;` — клавиши, которые в EN-раскладке не граница, потому что
/// в RU на тех же клавишах буквы б/ю/ж). Возвращает `(префикс, срез)`:
/// конвертируется префикс, срез переносится за замену, оставаясь на экране.
/// Всегда `(word, "")` при отсутствии отрезка и для любой раскладки, кроме
/// EnUs: в RU эти символы — настоящие границы и никогда не клеятся, а
/// слово вида «руддщю» (ю с клавиши DOT) должно остаться нетронутым.
fn split_trailing_glued_punct(word: &str, token_layout: Layout) -> (&str, &str) {
    if token_layout != Layout::EnUs {
        return (word, "");
    }
    // Отрезок ASCII — байтовый подсчёт даёт валидную границу символа.
    let run_len = word
        .bytes()
        .rev()
        .take_while(|byte| matches!(byte, b',' | b'.' | b';'))
        .count();
    let start = word.len() - run_len;
    (&word[..start], &word[start..])
}

/// общее решение для граничной ветки (и ручного DoubleShift-пути):
/// сначала решается ВСЕ слово как раньше; только если оно не Replace и у
/// него есть приклеенный пунктуационный хвост — решается префикс без хвоста.
/// Возвращает `(decision, decided_word, punct_suffix)`: при Replace префикса
/// решением становится оно, decided_word — префикс, suffix — срез; во всех
/// остальных случаях — исходное решение по всему слову и пустой suffix.
/// Парные токены («f,f;eh» → «абажур») продолжают работать: целое слово
/// пробуется всегда первым. `process_token` чиста (ничего не записывает),
/// второй вызов безопасен; контекст клонируется только когда второй вызов
/// реально возможен (есть непустой срез).
fn decide_with_punct_peel(
    guard: &mut DaemonApp,
    word: &str,
    token_layout: Layout,
    context: DecisionContext,
) -> (Decision, String, String) {
    let (prefix, run) = split_trailing_glued_punct(word, token_layout);
    if run.is_empty() || prefix.is_empty() {
        let decision = guard.process_token(word, context);
        return (decision, word.to_string(), String::new());
    }

    let decision = guard.process_token(word, context.clone());
    if matches!(decision.action, DecisionAction::Replace) {
        return (decision, word.to_string(), String::new());
    }

    let prefix_decision = guard.process_token(prefix, context);
    if matches!(prefix_decision.action, DecisionAction::Replace) {
        (prefix_decision, prefix.to_string(), run.to_string())
    } else {
        (decision, word.to_string(), String::new())
    }
}

/// Чёрный список клавиш, разрывающих текущее слово (паритет Caramba —
/// ровно эти VK): навигация (PgUp/PgDn/Home/End/
/// стрелки), Ins/Del, Print, Win (L/R), NumLock/ScrollLock. Нажатие такой
/// клавиши завершает слово: токен сбрасывается без конвертации.
///
/// KEY_ESC в наборе Caramba отсутствует, но сохранён здесь намеренно
/// (проектное решение): ESC и раньше завершал слово, и удаление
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
    /// Wave A3: смена presence primary selection от metadata-only watcher'а.
    /// `None` — watcher недоступен/переподключается (fallback на gesture-гейт);
    /// `initial` — первое событие (re)connect-сессии (state sync, не новое
    /// выделение; не сбрасывает consumed).
    PrimarySelectionChanged { present: Option<bool>, initial: bool },
}

/// множество физически зажатых клавиш,
/// которое обновляют клавиатурные ридеры в своём потоке — независимо от того,
/// обработал ли бэкенд-цикл уже соответствующее событие. Перед инъекцией
/// замены цикл ждёт отпускания синтезируемых клавиш (в частности граничного
/// пробела): композитор/приложение, у которого физическая клавиша ещё зажата,
/// может отбросить синтетическое нажатие той же клавиши, из-за чего пробел
/// после исправления исчезал. Ожидание ограничено таймаутом: зависший сэмпл
/// или пропущенное отпускание не блокируют замену навсегда.
const HELD_KEY_WORDS: usize = 12;
const KEY_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(1);

#[derive(Debug, Default)]
pub(crate) struct HeldKeys {
    words: [AtomicU64; HELD_KEY_WORDS],
}

impl HeldKeys {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Отметить клавишу зажатой/отпущенной (код клавиши < 768: KEY_MAX).
    pub(crate) fn record(&self, key: Key, pressed: bool) {
        let code = usize::from(key.code());
        let Some(word) = self.words.get(code / 64) else {
            return;
        };
        let mask = 1u64 << (code % 64);
        if pressed {
            word.fetch_or(mask, Ordering::AcqRel);
        } else {
            word.fetch_and(!mask, Ordering::AcqRel);
        }
    }

    pub(crate) fn is_held(&self, key: Key) -> bool {
        let code = usize::from(key.code());
        let Some(word) = self.words.get(code / 64) else {
            return false;
        };
        word.load(Ordering::Acquire) & (1u64 << (code % 64)) != 0
    }

    /// Ждёт, пока ни одна из `keys` не будет физически зажата, но не дольше
    /// `timeout`. Возвращает фактически потраченное время.
    pub(crate) fn wait_until_released(&self, keys: &[Key], timeout: Duration) -> Duration {
        let started = Instant::now();
        if keys.is_empty() {
            return Duration::ZERO;
        }
        let deadline = started + timeout;
        let mut next_pulse = started + watchdog::PROGRESS_PULSE_INTERVAL;
        loop {
            if !keys.iter().any(|key| self.is_held(*key)) {
                return started.elapsed();
            }
            let now = Instant::now();
            if now >= deadline {
                return started.elapsed();
            }
            if now >= next_pulse {
                watchdog::progress_tick();
                next_pulse = now + watchdog::PROGRESS_PULSE_INTERVAL;
            }
            thread::sleep(KEY_RELEASE_POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
        }
    }
}

/// Отправная половина канала событий ввода со счётчиком непрочитанных батчей
/// (K1/M4): ридеры резервируют батч в счётчике (`reserve_batch`) ДО подсчёта
/// press'ов (`count_presses`) — press, попавший в замер бэкенда, всегда имеет
/// уже видимый pending-батч; бэкенд-цикл потребляет батч
/// (`consume_pending_batch`). Граница слова при ненулевой живой оценке
/// непрочитанных press'ов ([`RuntimeState::unread_presses`]) откладывает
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
    /// L3: общий с бэкенд-циклом трекер физически зажатых клавиш.
    held_keys: Arc<HeldKeys>,
}

impl EventQueue {
    fn new(sender: mpsc::Sender<ReaderMessage>) -> Self {
        Self {
            sender,
            pending_batches: Arc::new(AtomicUsize::new(0)),
            physical_press_counter: Arc::new(AtomicU64::new(0)),
            held_keys: Arc::new(HeldKeys::new()),
        }
    }

    /// L3: обновить состояние физически зажатых клавиш по батчу ридера до
    /// его отправки в очередь — бэкенд-цикл может быть занят ожиданием
    /// отпускания и увидит отпускание через общий `held_keys`, не дожидаясь
    /// обработки очереди.
    fn update_held_keys(&self, batch: &[PlatformInputEvent]) {
        for event in batch {
            match event {
                PlatformInputEvent::KeyPress { key } => self.held_keys.record(*key, true),
                PlatformInputEvent::KeyRelease { key } => self.held_keys.record(*key, false),
                PlatformInputEvent::KeyRepeat { .. }
                | PlatformInputEvent::MousePress { .. }
                | PlatformInputEvent::MouseRelease { .. }
                | PlatformInputEvent::MouseDragMotion { .. } => {}
            }
        }
    }

    /// K6 (a) + M4: резервирование батча в `pending_batches` ДО инкремента
    /// счётчика press'ов. Инвариант гонки K6 (b): press, попавший в замер
    /// бэкенда, всегда имеет уже видимый pending-батч — иначе бэкенд мог бы
    /// пройти обе проверки (pending и дельта) с press'ом, «спрятанным» в
    /// базовой линии. Резерв безусловен; закрытый приёмник обнаруживает
    /// [`Self::send_reserved_batch`] (снимает резерв и останавливает ридер).
    fn reserve_batch(&self) {
        self.pending_batches.fetch_add(1, Ordering::Release);
    }

    /// K6 (a): инкремент общего счётчика press-событий батча — вызывается
    /// ридерами после [`Self::reserve_batch`] и до отправки. Считаются
    /// нажатия и автоповторы клавиш и клики мыши (тоже «press», двигающий
    /// курсор): любой из них в окне инъекции — повод отложить замену.
    /// Отпускания счётчик не двигают: курсор они не перемещают
    /// (ср. [`event_moves_cursor`]).
    fn count_presses(&self, batch: &[PlatformInputEvent]) {
        let presses = batch.iter().filter(|event| is_cursor_press(event)).count();
        if presses > 0 {
            self.physical_press_counter
                .fetch_add(presses as u64, Ordering::Release);
        }
    }

    /// Отправка зарезервированного батча ([`Self::reserve_batch`] уже
    /// увеличил счётчик). `false` — приёмник закрыт (цикл останавливается);
    /// резерв снимается насыщающе, чтобы не оставить фантомный pending.
    fn send_reserved_batch(&self, batch: Vec<PlatformInputEvent>) -> bool {
        if self.sender.send(ReaderMessage::Batch(batch)).is_ok() {
            return true;
        }
        consume_pending_batch(&self.pending_batches);
        false
    }

    fn send_error(&self, message: String) -> bool {
        self.sender.send(ReaderMessage::Error(message)).is_ok()
    }

    /// Wave A3: отправить событие presence primary selection. Не press:
    /// `reserve_batch`/`count_presses` не вызываются (счётчик и очередь
    /// батчей K6/M4 не затрагиваются). `None` — watcher недоступен;
    /// `initial` — state sync после (re)connect.
    fn send_primary_selection_changed(&self, present: Option<bool>, initial: bool) -> bool {
        self.sender
            .send(ReaderMessage::PrimarySelectionChanged { present, initial })
            .is_ok()
    }
}

/// K6 (a): событие класса «press», двигающее курсор — нажатие/автоповтор
/// клавиши или клик мыши. Единый предикат ридеров ([`EventQueue::count_presses`])
/// и бэкенд-цикла (учёт `processed_presses`): расхождение определений
/// сделало бы `unread_presses` недостоверным.
fn is_cursor_press(event: &PlatformInputEvent) -> bool {
    event.is_press() || matches!(event, PlatformInputEvent::MousePress { .. })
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

/// Исход проверки DoubleShift на событии Shift (T2): второй тап,
/// распознанный в окне на нажатии, не срабатывает сразу — жест
/// срабатывает на отпускании второго тапа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleShiftCheck {
    /// Событие не распознано как часть жеста.
    Ignore,
    /// Второй тап нажат в окне: нажатие поглощается, конвертация ждёт
    /// отпускания второго тапа.
    SecondTapPending,
    /// Второй тап отпущен в пределах `hold_cancel`: жест срабатывает.
    Fired,
    /// Второй тап удерживался не меньше `hold_cancel`: жест отменён
    /// (нажатие уже поглощено, отпускание тоже поглощается).
    Cancelled,
}

/// Второй тап DoubleShift, нажатый в окне и ожидающий отпускания (T2):
/// момент нажатия нужен для проверки `hold_cancel` на отпускании.
#[derive(Debug, Clone, Copy)]
struct PendingDoubleShiftSecondTap {
    pressed_at: Instant,
}

#[derive(Debug)]
pub(crate) struct RuntimeState {
    token: String,
    token_layout: Layout,
    token_window: Option<ActiveWindowContext>,
    /// M10: тестовый шов подмены текущего контекста окна для CompletedWord
    /// (`Some(None)` — окна нет, `Some(Some(ctx))` — заданное окно).
    #[cfg(test)]
    window_context_override: Option<Option<ActiveWindowContext>>,
    consumed_release_keys: Vec<Key>,
    modifiers: ModifierState,
    suppressor: InjectionSuppressor,
    /// Пассивный захват (passive/X11 RECORD): ввод не изымается, события
    /// доходят до системы сами. Системный аккорд Alt+Shift переключает
    /// раскладку сам — демону нельзя дублировать SwitchLayout.
    passive_capture: bool,
    /// Стейт-машина двойного Shift (T1.5, тайминги Caramba 100/300/750).
    double_shift: DoubleShiftDetector,
    /// T2: второй тап DoubleShift нажат в окне и ждёт отпускания — жест
    /// срабатывает на отпускании, когда физический Shift уже не зажат.
    double_shift_second_tap: Option<PendingDoubleShiftSecondTap>,
    /// M8: клавиши Shift, чьё нажатие второго тапа DoubleShift уже ушло в
    /// систему через инжектор (grab-режим). Отпускание каждой такой клавиши
    /// обязано уйти в систему ровно один раз — перед конвертацией/отменой.
    forwarded_double_shift_taps: Vec<Key>,
    /// Стейт-машина одиночного Shift (T3.3, Д4, окно features.
    /// singleshift_window_ms).
    single_shift: SingleShiftDetector,
    /// Флаг смены активного окна (T4.1): наблюдатель фокуса выставляет,
    /// бэкенд-цикл потребляет через `consume_focus_change`.
    focus_changed: Arc<AtomicBool>,
    recent_auto_correction: Option<RecentAutoCorrection>,
    /// K1/M5: число press-событий (ключи, автоповторы, клики мыши), уже
    /// потреблённых бэкенд-циклом из канала. Вместе с общим счётчиком
    /// ридеров ([`Self::physical_press_counter`]) даёт живую оценку
    /// «непрочитанных press'ов» ([`Self::unread_presses`]): отпускания
    /// курсор не двигают и в оценку не попадают (протухший снапшот сырых
    /// событий переоткладывал замены и мог скрыть press, пришедший во время
    /// Force-опроса границы — гонка M4).
    processed_presses: u64,
    /// K1: автозамена, отложенная с границы слова до ближайшей тишины
    /// (`execute_deferred_replacement`); отменяется любым новым вводом
    /// (handle_event) и сменой активного окна (consume_focus_change).
    pending_replacement: Option<DeferredReplacement>,
    /// L2: последнее слово, завершённое на границе токена (для жеста
    /// DoubleShift/хоткея на пустом буфере токена).
    completed_word: Option<CompletedWord>,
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
    /// Общий с ридерами трекер физически зажатых клавиш — перед инъекцией
    /// замены в passive-режиме (когда `physical_held_keys` передаётся в
    /// [`replace_last_token_with_context`]) ждём отпускания синтезируемых
    /// клавиш, чтобы композитор не отбросил synthetic press зажатой
    /// физической клавиши (наблюдавшийся дефект «съеденный пробел»).
    held_keys: Arc<HeldKeys>,
    /// K12 (a)/X5: момент завершения последнего настоящего жеста выделения
    /// (drag/двойной клик ЛКМ, см. [`SelectionGestureTracker`], либо явное
    /// клавиатурное расширение Shift+навигация/Ctrl+A; обычный клик маркер
    /// не ставит). primary selection в системе хранится вечно, поэтому
    /// непустое выделение само по себе не означает жест «над выделением»:
    /// активность определяется свежестью жеста
    /// ([`Self::selection_input_active`]).
    mouse_drag_end: Option<Instant>,
    /// Wave A3: состояние metadata-only watcher'а primary selection
    /// (`ext-data-control-v1`). `None` — watcher недоступен/не запущен
    /// (работает legacy gesture-гейт свежести); `Some(present)` — watcher
    /// активен, latest presence offer'а. Содержимое watcher не читает.
    primary_selection_present: Option<bool>,
    /// L3: момент последнего свежего primary offer (non-initial `Some(true)`
    /// от watcher'а). `None` до первого реального offer'а, после
    /// initial/reconnect и при `Some(false)`/`None` — stale-offer никогда не
    /// считается свежим независимо от прошлых событий.
    last_primary_offer_at: Option<Instant>,
    /// M10-подобный тестовый шов L3: подмена контекста активного окна именно
    /// для guarded Ctrl+C fallback (`Some(None)` — окна нет), чтобы unit-тесты
    /// не зависели от live desktop/GUI.
    #[cfg(test)]
    fallback_window_override: Option<Option<ActiveWindowContext>>,
    /// Wave A3.1: текущее выделение уже израсходовано конвертацией
    /// (one-shot, паритет Caramba): следующий DoubleShift без нового
    /// выделения/набранного слова ничего не делает. Сбрасывается новым
    /// жестом выделения или новым primary offer'ом (с debounce).
    selection_consumed: bool,
    /// Момент израсходования выделения — для debounce повторного взведения.
    selection_consumed_at: Option<Instant>,
    /// X5: трекер жеста выделения (drag/double-click ЛКМ) по событиям мыши.
    selection_gesture: SelectionGestureTracker,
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
    /// B1: неизменяемый снимок хоткеев/таймингов/флагов фич (Arc за
    /// маленьким мьютексом снимка). Заполняется при старте бэкенд-потока и
    /// перестраивается циклом при ReloadConfig (`sync_hotkey_snapshot`);
    /// горячий путь события только клонирует Arc. None — до первой
    /// инициализации (тестовые конструкторы без конфига инициализируют
    /// лениво первым событием).
    hotkey_snapshot: Option<HotkeySnapshotStore>,
    /// K12c: источник фактического CapsLock для инъекции замены
    /// ([`effective_injection_caps_lock`]). Производственное значение —
    /// [`myswitcher_platform::query_physical_caps_lock`] (EVIOCGLED
    /// физических клавиатур). Поле, а не прямой вызов — шов для тестов:
    /// unit-среда не может открыть /dev/input (по аналогии с
    /// `doubleshift_selection_reader`).
    caps_lock_probe: fn() -> Option<bool>,
    /// T5b: mid-word guard (generation one-flip per physical press); reset at
    /// word boundary/focus change via `clear_token`.
    midword_guard: midword::MidwordGuard,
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
            Arc::new(HeldKeys::new()),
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
        // M8/M9: тестовые сценарии handle_event по умолчанию моделируют
        // пассивный захват (события уже доходят до системы, журнал содержит
        // только инъекции); grab-пины явно ставят passive_capture = false.
        state.passive_capture = true;
        state
    }

    /// T4.1: состояние, связанное с потоком-наблюдателем фокуса общим
    /// флагом (`spawn_focus_watcher`); K6 (a): счётчик press'ов — тот же
    /// Arc, что инкрементируют ридеры (`EventQueue.physical_press_counter`).
    fn with_focus_tracking(
        initial_layout: Layout,
        focus_changed: Arc<AtomicBool>,
        physical_press_counter: Arc<AtomicU64>,
        held_keys: Arc<HeldKeys>,
    ) -> Self {
        Self {
            token: String::new(),
            token_layout: initial_layout,
            token_window: None,
            #[cfg(test)]
            window_context_override: None,
            consumed_release_keys: Vec::new(),
            modifiers: ModifierState::default(),
            suppressor: InjectionSuppressor::new(),
            passive_capture: false,
            double_shift: DoubleShiftDetector::new(),
            double_shift_second_tap: None,
            forwarded_double_shift_taps: Vec::new(),
            single_shift: SingleShiftDetector::new(),
            focus_changed,
            recent_auto_correction: None,
            processed_presses: 0,
            pending_replacement: None,
            completed_word: None,
            layout_cache: None,
            physical_press_counter,
            held_keys,
            mouse_drag_end: None,
            selection_gesture: SelectionGestureTracker {
                held: None,
                moved: false,
                last_click_end: None,
                last_matched_release: None,
            },
            last_keyboard_press: None,
            primary_selection_present: None,
            last_primary_offer_at: None,
            #[cfg(test)]
            fallback_window_override: None,
            selection_consumed: false,
            selection_consumed_at: None,
            hotkey_snapshot: None,
            doubleshift_selection_reader: selected_text::capture_selection_text,
            caps_lock_probe: myswitcher_platform::query_physical_caps_lock,
            midword_guard: midword::MidwordGuard::new(),
        }
    }

    /// B1: снимок хоткеев/таймингов/фич для горячего пути события.
    /// Возвращает Arc<HotkeySnapshot> (только клонирование Arc на каждом
    /// событии); если снимок ещё не собран (тестовые RuntimeState без
    /// стартового sync), собирает его один раз из DaemonApp.
    fn hotkey_snapshot(&mut self, app: &Arc<Mutex<DaemonApp>>) -> Arc<HotkeySnapshot> {
        if let Some(store) = &self.hotkey_snapshot {
            return store.load();
        }
        let snapshot = {
            let guard = app.lock();
            HotkeySnapshot::from_daemon(&guard)
        };
        let store = HotkeySnapshotStore::new(snapshot);
        let loaded = store.load();
        self.hotkey_snapshot = Some(store);
        loaded
    }

    /// B1: перестроить снимок из текущего состояния DaemonApp, если конфиг
    /// изменился (ReloadConfig). Вызывается циклом бэкенда на границе
    /// итерации, а не на каждом нажатии; возвращает true при подмене.
    fn sync_hotkey_snapshot(&mut self, app: &Arc<Mutex<DaemonApp>>) -> bool {
        if let Some(store) = &self.hotkey_snapshot {
            let guard = app.lock();
            return store.refresh_from_daemon(&guard);
        }
        let snapshot = {
            let guard = app.lock();
            HotkeySnapshot::from_daemon(&guard)
        };
        self.hotkey_snapshot = Some(HotkeySnapshotStore::new(snapshot));
        true
    }

    /// K1/M4: живая оценка непрочитанных press-событий — всё, что ридеры
    /// уже посчитали, но бэкенд-цикл ещё не обработал (хвост текущего батча
    /// плюс батчи в канале). Читается в момент решения о откладке (граница
    /// слова): в отличие от снапшота перед обработкой события, видит press,
    /// засчитанный ридером во время Force-опроса раскладки.
    fn unread_presses(&self) -> u64 {
        self.physical_press_counter
            .load(Ordering::Acquire)
            .saturating_sub(self.processed_presses)
    }

    fn clear_token(&mut self) {
        self.token.clear();
        self.token_window = None;
        // L2: сброс токена инвалидирует запись завершённого слова (смена
        // фокуса, клик, навигация, смена раскладки). Граничная ветка ставит
        // новую запись ПОСЛЕ restore_token_buffer, который вызывает этот метод.
        self.completed_word = None;
        // T5b: word boundary/focus change/dropped token context clears the
        // mid-word generation guard.
        self.midword_guard.reset();
    }

    /// T3 (a): закэшированная раскладка, если кэш ещё свежий (TTL не истёк).
    pub(crate) fn fresh_cached_layout(&self) -> Option<Layout> {
        let (layout, at) = self.layout_cache.as_ref()?;
        (at.elapsed() < LAYOUT_CACHE_TTL).then(|| layout.clone())
    }

    /// T3 (a): заполнить кэш раскладки. После подтверждённого switch_to
    /// (switch_layout_verified) значение подтверждено реальными опросами
    /// poll_layout_until; в optimistic-путях (хоткей SwitchLayout,
    /// switch_to_en_on_focus) — как и active_layout, кэш оптимистичен:
    /// фактическое состояние подхватит TTL-обновление.
    pub(crate) fn refresh_layout_cache(&mut self, layout: Layout) {
        // L2: любая смена раскладки (внешняя, daemon switch_to, хоткей,
        // switch_to_en_on_focus) инвалидирует запись завершённого слова.
        // Простое обновление TTL-кэша той же раскладкой запись не трогает.
        let cache_changed = self
            .layout_cache
            .as_ref()
            .is_some_and(|(cached, _)| *cached != layout);
        let word_mismatch = self
            .completed_word
            .as_ref()
            .is_some_and(|word| word.token_layout != layout);
        if cache_changed || word_mismatch {
            self.completed_word = None;
        }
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

    /// K12 (a)/X5: фиксация завершения настоящего жеста выделения
    /// (drag/двойной клик ЛКМ — решает [`SelectionGestureTracker::on_release`];
    /// обычный клик сюда не попадает; L3: также явное клавиатурное
    /// расширение Shift+навигация/Ctrl+A). Время передаётся снаружи
    /// (как в `track_single_shift`) — тесты подставляют Instant без
    /// реального ожидания.
    fn note_mouse_drag_end(&mut self, now: Instant) {
        self.mouse_drag_end = Some(now);
        // Новый жест выделения (drag/двойной клик или клавиатурное
        // расширение) снова взводит selection-путь после previous one-shot.
        self.rearm_selection_consumed();
    }

    /// Wave A3.1: отметить текущее выделение израсходованным конвертацией.
    fn mark_selection_consumed(&mut self, now: Instant) {
        self.selection_consumed = true;
        self.selection_consumed_at = Some(now);
    }

    /// Снова разрешить selection-путь (новый жест выделения / новый primary
    /// offer после debounce / переподключение watcher'а).
    fn rearm_selection_consumed(&mut self) {
        self.selection_consumed = false;
        self.selection_consumed_at = None;
    }

    /// K12 (a): фиксация клавиатурной активности (не-модификаторное нажатие
    /// или автоповтор). Время передаётся снаружи — тесты подставляют Instant.
    fn note_keyboard_press(&mut self, now: Instant) {
        self.last_keyboard_press = Some(now);
        // L3: обычный набор после выделения инвалидирует/израсходует
        // выделение; новый жест выделения/свежий offer взводят заново.
        self.mark_selection_consumed(now);
    }

    /// Wave A3/A3.1: событие metadata-only watcher'а primary selection.
    /// При появлении/смене primary (`Some(true)`, не initial) сбрасываются
    /// устаревший токен, запись завершённого слова, отложенная автозамена и
    /// старый gesture-маркер; израсходованное выделение снова взводится по
    /// новому offer'у только после `SELECTION_WATCHER_REARM_DEBOUNCE`.
    /// `initial` (первое событие (re)connect) только синхронизирует presence
    /// и не сбрасывает consumed/токен. `Some(false)` — primary нет; `None` —
    /// watcher недоступен/переподключается (gesture-fallback). Текст не
    /// логируется.
    fn note_primary_selection_changed(&mut self, present: Option<bool>, initial: bool) {
        let now = Instant::now();
        let changed = self.primary_selection_present != present;
        self.primary_selection_present = present;
        if present == Some(true) && !initial {
            // L3: только реальный новый offer даёт свежесть; initial/reconnect
            // и present=false/None не взводят и не делают старый primary
            // «свежим».
            self.last_primary_offer_at = Some(now);
            self.clear_token();
            self.pending_replacement = None;
            self.mouse_drag_end = None;
            self.recent_auto_correction = None;
            if self.selection_consumed
                && selection_rearm_allowed(
                    self.selection_consumed_at,
                    now,
                    SELECTION_WATCHER_REARM_DEBOUNCE,
                )
            {
                self.rearm_selection_consumed();
            }
        } else {
            self.last_primary_offer_at = None;
        }
        if changed {
            match present {
                Some(value) => info!("primary selection watcher: present={value}"),
                None => {
                    info!("primary selection watcher: unavailable; using gesture fallback")
                }
            }
        }
    }

    /// K12 (a)/X5: активно ли выделение по свежести ввода (см.
    /// [`selection_input_active`]) — завершение жеста выделения (drag ЛКМ
    /// или двойной клик) самое свежее из трекинговых событий ввода и не
    /// старше [`SELECTION_FRESHNESS_WINDOW`].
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

    /// M10: текущий контекст активного окна/поля (как DoubleShift/selection);
    /// в тестах подменяется швом без обращения к рабочему столу.
    fn capture_current_window_context(&self) -> Option<ActiveWindowContext> {
        #[cfg(test)]
        if let Some(context) = &self.window_context_override {
            return context.clone();
        }
        capture_active_window_context()
    }

    /// L3: контекст активного окна для guarded Ctrl+C fallback (production —
    /// [`capture_active_window_context`]; в тестах подменяется швом, чтобы
    /// fallback-тесты не зависели от live desktop).
    fn capture_selection_fallback_window_context(&self) -> Option<ActiveWindowContext> {
        #[cfg(test)]
        if let Some(context) = &self.fallback_window_override {
            return context.clone();
        }
        capture_active_window_context()
    }

    fn hotkey_modifiers(&self) -> crate::hotkeys::HotkeyModifiers {
        crate::hotkeys::HotkeyModifiers {
            ctrl: self.modifiers.ctrl,
            shift: self.modifiers.shift(),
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

    /// M8: запомнить, что нажатие Shift второго тапа DoubleShift уже ушло в
    /// систему через инжектор (grab-режим) — его отпускание нельзя глотать.
    fn note_forwarded_double_shift_tap(&mut self, key: Key) {
        if !self.forwarded_double_shift_taps.contains(&key) {
            self.forwarded_double_shift_taps.push(key);
        }
    }

    /// M8: забрать признак переадресованного нажатия Shift; `true` — это
    /// отпускание обязано уйти в систему симметрично.
    fn take_forwarded_double_shift_tap(&mut self, key: Key) -> bool {
        let Some(index) = self
            .forwarded_double_shift_taps
            .iter()
            .position(|item| *item == key)
        else {
            return false;
        };
        self.forwarded_double_shift_taps.remove(index);
        true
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

    fn decision_context_for_window(
        window: Option<&ActiveWindowContext>,
        active_layout: Layout,
        manual: bool,
    ) -> DecisionContext {
        DecisionContext {
            active_layout,
            previous_token: None,
            app_name: window.and_then(|item| item.app_name.clone()),
            window_class: window.and_then(|item| item.window_class.clone()),
            field_kind: window.map(|item| item.field_kind).unwrap_or(FieldKind::Normal),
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
        self.double_shift_second_tap = None;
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
    fn track_single_shift(
        &mut self,
        side: ShiftSide,
        phase: KeyPhase,
        now: Instant,
        hold_cancel: Duration,
    ) {
        match phase {
            KeyPhase::Press => self.single_shift.on_shift_press(side, now),
            // Автоповтор: Shift всё ещё удерживается — тап не завершён.
            KeyPhase::Repeat => {}
            KeyPhase::Release => self.single_shift.on_shift_release(side, now, hold_cancel),
        }
    }

    /// Окно одиночного тапа истекло без второго тапа (T3.3): жест
    /// распознан и потреблён.
    fn take_single_shift_expired(&mut self, now: Instant, window: Duration) -> bool {
        self.single_shift.take_expired(now, window)
    }

    /// Стейт-машина DoubleShift (T1.5, паритет Caramba, T2): возвращает
    /// [`DoubleShiftCheck::Fired`] на отпускании второго тапа, если пауза
    /// между тапами попала в окно `[min_gap, window]`, между тапами не было
    /// других клавиш, а удержание Shift не превысило `hold_cancel`. Нажатие
    /// второго тапа в окне лишь откладывает жест (`SecondTapPending`):
    /// пока физический Shift ещё зажат, пассивный композитор конвертировал
    /// бы инъекцию в верхний регистр. Удержание второго тапа не меньше
    /// `hold_cancel` отменяет жест на отпускании (`Cancelled`). Автоповторы
    /// и отпускания вне второго тапа жест не завершают.
    fn check_double_shift(
        &mut self,
        side: ShiftSide,
        phase: KeyPhase,
        now: Instant,
        timings: &SplitShiftTimings,
    ) -> DoubleShiftCheck {
        match phase {
            KeyPhase::Press => {
                if self.double_shift.on_shift_press(side, now, timings) {
                    // Второй тап в окне: жест сработает на его отпускании,
                    // момент нажатия нужен для проверки hold_cancel.
                    self.double_shift_second_tap =
                        Some(PendingDoubleShiftSecondTap { pressed_at: now });
                    DoubleShiftCheck::SecondTapPending
                } else {
                    // Новое нажатие Shift до отпускания второго тапа
                    // начинает новую последовательность — отложенный жест
                    // отменяется (как и в стейт-машине).
                    self.double_shift_second_tap = None;
                    DoubleShiftCheck::Ignore
                }
            }
            // Автоповтор: Shift всё ещё удерживается — решение о тапе
            // принимается по фактическому отпусканию.
            KeyPhase::Repeat => DoubleShiftCheck::Ignore,
            KeyPhase::Release => {
                self.double_shift.on_shift_release(side, now, timings);
                let Some(pending) = self.double_shift_second_tap else {
                    return DoubleShiftCheck::Ignore;
                };
                if self.modifiers.shift() {
                    // Другая клавиша Shift ещё физически удерживается: тап
                    // не завершён, ждём отпускания всех Shift.
                    return DoubleShiftCheck::Ignore;
                }
                self.double_shift_second_tap = None;
                if now.saturating_duration_since(pending.pressed_at) >= timings.hold_cancel {
                    // Удержание второго тапа — модификатор, а не тап: жест
                    // отменяется (та же граница, что для первого тапа).
                    DoubleShiftCheck::Cancelled
                } else {
                    DoubleShiftCheck::Fired
                }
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
    /// Левая и правая Shift отслеживаются независимо: отпускание одной
    /// клавиши не должно сбрасывать модификатор, пока удерживается другая
    /// (смешанные паттерны «одна зажата — другая тапает»).
    left_shift: bool,
    right_shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
    caps_lock: bool,
}

impl ModifierState {
    fn update(&mut self, key: Key, value: i32) {
        let pressed = value != 0;

        match key {
            Key::KEY_LEFTSHIFT => self.left_shift = pressed,
            Key::KEY_RIGHTSHIFT => self.right_shift = pressed,
            Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL => self.ctrl = pressed,
            Key::KEY_LEFTALT | Key::KEY_RIGHTALT => self.alt = pressed,
            Key::KEY_LEFTMETA | Key::KEY_RIGHTMETA => self.meta = pressed,
            Key::KEY_CAPSLOCK if value == 1 => self.caps_lock = !self.caps_lock,
            _ => {}
        }
    }

    /// Агрегат «удерживается хотя бы одна Shift»: кейстрок и хоткеи видят
    /// Shift как единый модификатор, но состояние каждой клавиши раздельное.
    fn shift(&self) -> bool {
        self.left_shift || self.right_shift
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
    use super::evdev_fallback_mode;
    use super::is_capture_refusal;
    use super::should_clear_last_error;
    use super::is_modifier_key;
    use super::readers_to_spawn;
    use super::refuse_capture_without_layout_control;
    use super::LiveReaderRegistry;
    use crate::replacement::{replace_last_token, replace_selected_text, HeldKeysTimeout};
    use super::selection_input_active;
    use super::split_trailing_glued_punct;
    use super::split_trailing_hyphen;
    use super::{
        apply_passive_override, consume_focus_change, handle_event, poll_single_shift_expiry,
        preflight_grab_all, sync_layout, verify_poll_delay, DoubleShiftCheck, EventQueue,
        GrabDevices, HeldKeys, InjectionSuppressed, KeyPhase, LayoutPollMode, RacePolicy,
        ReaderMessage, RecoveryBackoff, ReplaceParams, ReplacementRaced, RuntimeState,
        SelectionGestureTracker, SELECTION_FRESHNESS_WINDOW, SwitchTimings,
    };
    use crate::app::DaemonApp;
    use crate::hotkeys::{ShiftSide, SplitShiftTimings};
    use crate::watchdog::{self, GrabRegistry};
    use std::io;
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

    thread_local! {
        /// T5: thread-local приёмник INFO-логов; глобальный тестовый
        /// подписчик пишет сюда на потоке-владельце и в sink на остальных,
        /// поэтому callsite-interest кэш tracing не зависит от гонки
        /// параллельных scoped-подписчиков.
        static TEST_LOG_CAPTURE: std::cell::RefCell<
            Option<Arc<std::sync::Mutex<Vec<u8>>>>,
        > = const { std::cell::RefCell::new(None) };
    }

    struct ThreadCapture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for ThreadCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct ThreadCaptureWriter;

    impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for ThreadCaptureWriter {
        type Writer = ThreadCapture;

        fn make_writer(&'a self) -> Self::Writer {
            let buffer = TEST_LOG_CAPTURE.with(|cell| cell.borrow().clone());
            ThreadCapture(
                buffer.unwrap_or_else(|| Arc::new(std::sync::Mutex::new(Vec::new()))),
            )
        }
    }

    fn install_test_log_subscriber() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(ThreadCaptureWriter)
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
    }

    struct CaptureReset;

    impl Drop for CaptureReset {
        fn drop(&mut self) {
            TEST_LOG_CAPTURE.with(|cell| *cell.borrow_mut() = None);
        }
    }

    fn with_info_capture<R>(f: impl FnOnce() -> R) -> (R, String) {
        install_test_log_subscriber();
        let buffer = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        TEST_LOG_CAPTURE.with(|cell| *cell.borrow_mut() = Some(Arc::clone(&buffer)));
        let _reset = CaptureReset;
        let result = f();
        let logs = String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned();
        (result, logs)
    }

    #[test]
    fn x4_refuse_capture_without_layout_control_rejects_noop() {
        let error = refuse_capture_without_layout_control("noop").unwrap_err();
        assert!(error.contains("refusing to capture input"));
        // Полные имена бэкендов из spawn_* обязаны ловиться так же.
        assert!(refuse_capture_without_layout_control("evdev/noop").is_err());
        assert!(refuse_capture_without_layout_control("x11-capture/noop").is_err());
    }

    #[test]
    fn x4_refuse_capture_without_layout_control_allows_real_controllers() {
        assert!(refuse_capture_without_layout_control("evdev/kde-dbus").is_ok());
        assert!(refuse_capture_without_layout_control("x11-capture/x11").is_ok());
        assert!(refuse_capture_without_layout_control("").is_ok());
    }

    #[test]
    fn x4_refusal_forces_evdev_fallback_mode_where_degraded_is_none() {
        // Review F1: noop-отказ случается ровно там, где evdev_degraded_mode
        // = None (Headless / выключенный бэкенд сессии); fallback обязан
        // существовать и там (layout-only с Evdev/noop), прочие ошибки —
        // нет (проброс наверх как раньше).
        let default = BackendConfig::default();
        assert_eq!(
            evdev_fallback_mode(&default, SessionType::Headless, true),
            Some(BackendMode::Evdev)
        );
        assert_eq!(
            evdev_fallback_mode(&default, SessionType::Headless, false),
            None
        );

        let wayland_off = BackendConfig {
            enable_wayland: false,
            ..Default::default()
        };
        assert_eq!(
            evdev_fallback_mode(&wayland_off, SessionType::Wayland, true),
            Some(BackendMode::Evdev)
        );
        assert_eq!(
            evdev_fallback_mode(&wayland_off, SessionType::Wayland, false),
            None
        );

        let x11_off = BackendConfig {
            enable_x11: false,
            ..Default::default()
        };
        assert_eq!(
            evdev_fallback_mode(&x11_off, SessionType::X11, true),
            Some(BackendMode::Evdev)
        );
        assert_eq!(
            evdev_fallback_mode(&x11_off, SessionType::X11, false),
            None
        );

        // Обычный путь не изменился: живой бэкенд сессии предпочтительнее.
        assert_eq!(
            evdev_fallback_mode(&default, SessionType::Wayland, true),
            Some(BackendMode::Wayland)
        );
        assert_eq!(
            evdev_fallback_mode(&default, SessionType::Wayland, false),
            Some(BackendMode::Wayland)
        );
        assert_eq!(
            evdev_fallback_mode(&default, SessionType::X11, false),
            Some(BackendMode::X11)
        );
    }

    #[test]
    fn x4_refusal_last_error_survives_layout_poll_clearing() {
        // Review F2: degraded-старт/опрос не затирают отказ захвата, но
        // ошибку, выставленную самим опросом, по-прежнему снимают.
        let refusal = refuse_capture_without_layout_control("evdev/noop").unwrap_err();
        assert!(is_capture_refusal(&refusal));
        assert!(!is_capture_refusal("layout: evdev/noop: boom"));

        // Сообщение отказа опросом не сбрасывается…
        assert!(!should_clear_last_error(Some(&refusal), false));
        // …но сбрасывается, если его выставил сам опрос.
        assert!(should_clear_last_error(Some(&refusal), true));
        // Прочие сообщения и пустой слот опрос сбрасывает как раньше.
        assert!(should_clear_last_error(Some("layout: x11: boom"), false));
        assert!(should_clear_last_error(None, false));
    }

    #[test]
    fn gf02_reader_guard_marks_live_until_last_drop() {
        let registry = LiveReaderRegistry::new();
        assert!(!registry.is_live("a"));

        let first = registry.register("a");
        assert!(registry.is_live("a"));
        let second = registry.register("a");
        drop(first);
        assert!(registry.is_live("a"), "второй гард ещё держит путь");
        drop(second);
        assert!(!registry.is_live("a"));
    }

    #[test]
    fn gf02_readers_to_spawn_skips_live_paths() {
        let registry = LiveReaderRegistry::new();
        let guard_b = registry.register("b");
        assert_eq!(
            readers_to_spawn(["a", "b", "c"], &registry),
            vec!["a".to_string(), "c".to_string()]
        );

        let guard_a = registry.register("a");
        let guard_c = registry.register("c");
        assert!(readers_to_spawn(["a", "b", "c"], &registry).is_empty());
        drop((guard_a, guard_b, guard_c));
    }

    #[test]
    fn mouse_recovery_reenumeration_diff() {
        // Q5: recovery-тик обязан пере-enumerate мыши и спавнить ридеры только
        // для путей без живого ридера. Чистый диф без реальных узлов
        // /dev/input: в реестре один путь из трёх — вернуть только остальные.
        let registry = LiveReaderRegistry::new();
        let _live = registry.register("/dev/input/event4");
        let mice = [
            ("mouse-a", "/dev/input/event4"),
            ("mouse-b", "/dev/input/event7"),
            ("mouse-c", "/dev/input/event9"),
        ];
        let missing = readers_to_spawn(mice.iter().map(|(_, path)| *path), &registry);
        assert_eq!(
            missing,
            vec![
                "/dev/input/event7".to_string(),
                "/dev/input/event9".to_string()
            ]
        );
    }

    struct FakeGrabDevices {
        attempted: Vec<usize>,
        ungrabbed: Vec<usize>,
        fail_at: Option<usize>,
    }

    impl GrabDevices for FakeGrabDevices {
        fn grab_device(&mut self, index: usize) -> io::Result<()> {
            self.attempted.push(index);
            if self.fail_at == Some(index) {
                Err(io::Error::other("grab denied"))
            } else {
                Ok(())
            }
        }

        fn ungrab_device(&mut self, index: usize) -> io::Result<()> {
            self.ungrabbed.push(index);
            Ok(())
        }
    }

    #[test]
    fn preflight_grab_all_rolls_back_partial_grabs_on_failure() {
        let mut failed = FakeGrabDevices {
            attempted: Vec::new(),
            ungrabbed: Vec::new(),
            fail_at: Some(1),
        };
        let error = preflight_grab_all(&mut failed, 3).expect_err("grab at index 1 must fail");
        assert_eq!(error.0, 1);
        assert_eq!(failed.attempted, vec![0, 1]);
        assert_eq!(
            failed.ungrabbed,
            vec![0],
            "already grabbed devices must be released on preflight failure"
        );

        let mut ok = FakeGrabDevices {
            attempted: Vec::new(),
            ungrabbed: Vec::new(),
            fail_at: None,
        };
        assert!(preflight_grab_all(&mut ok, 3).is_ok());
        assert_eq!(ok.attempted, vec![0, 1, 2]);
        assert!(ok.ungrabbed.is_empty());

        let mut empty = FakeGrabDevices {
            attempted: Vec::new(),
            ungrabbed: Vec::new(),
            fail_at: Some(0),
        };
        assert!(preflight_grab_all(&mut empty, 0).is_ok());
        assert!(empty.attempted.is_empty());
    }

    #[test]
    fn passive_override_switches_once_and_updates_state() {
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let mut passive_capture = false;
        let registry = GrabRegistry::new();

        assert!(!apply_passive_override(
            Some(&registry),
            &mut state,
            &mut passive_capture
        ));
        assert!(!passive_capture);
        assert!(!state.passive_capture);

        assert!(!apply_passive_override(
            None,
            &mut state,
            &mut passive_capture
        ));

        registry.request_passive();
        assert!(apply_passive_override(
            Some(&registry),
            &mut state,
            &mut passive_capture
        ));
        assert!(passive_capture);
        assert!(state.passive_capture);

        // Повторные проверки не считаются новым переходом (warn один раз).
        assert!(!apply_passive_override(
            Some(&registry),
            &mut state,
            &mut passive_capture
        ));
    }

    #[test]
    fn udev_rules_cover_touchpads() {
        // L4a: touchpad-узел принадлежит группе input, а правила покрывали
        // только клавиатуры и мыши — пассивный ридер выделения не мог открыть
        // /dev/input/event* тачпада без правила для ID_INPUT_TOUCHPAD.
        let rules = include_str!("../../../systemd/myswitcher-udev.rules");
        assert!(
            rules.contains("ID_INPUT_TOUCHPAD"),
            "udev rules must match ID_INPUT_TOUCHPAD"
        );
        assert!(
            rules.contains(r#"ENV{ID_INPUT_TOUCHPAD}=="1", GROUP="myswitcher""#),
            "touchpad rule must grant the myswitcher group"
        );
        assert!(
            rules.lines().any(|line| line.contains("ATTRS{name}")
                && line.contains("*Touchpad*")
                && line.contains(r#"GROUP="myswitcher""#)),
            "touchpad name fallback rule must grant the myswitcher group"
        );
        // Существующее мышиное правило осталось нетронутым.
        assert!(rules.contains(r#"ENV{ID_INPUT_MOUSE}=="1", GROUP="myswitcher", MODE="0660""#));
    }

    #[test]
    fn gf02_panicking_reader_thread_releases_path() {
        let registry = LiveReaderRegistry::new();
        let thread_registry = registry.clone();
        let handle = thread::spawn(move || {
            let _guard = thread_registry.register("/dev/input/eventX");
            panic!("gf02: simulated reader thread panic");
        });
        assert!(handle.join().is_err());
        assert!(!registry.is_live("/dev/input/eventX"));
    }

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
        /// Конструктор журнала для тестового стенда (то же, что `default`).
        fn new() -> Self {
            Self::default()
        }

        fn push(&self, event: RecordedEvent) {
            self.events.lock().push(event);
        }

        fn snapshot(&self) -> Vec<RecordedEvent> {
            self.events.lock().clone()
        }
    }

    /// Общий стенд «журнал + мок-инжектор + мок-контроллер»: один EventLog
    /// на двоих — порядок switch_to/инъекций проверяется одним снимком.
    fn recording_rig(log: EventLog) -> (RecordingInjector, RecordingLayoutController) {
        (
            RecordingInjector::new(log.clone()),
            RecordingLayoutController::new(log),
        )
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

    /// Единый мок-инжектор: ничего не вводит, только записывает вызовы.
    /// `batched` включает запись пачки `emit_key_clicks` одним событием
    /// `EmitKeyClickBatch` (K6 (c)/K11); по умолчанию пачка раскладывается в
    /// press/release-события дефолтной реализации трейта — прежний журнал.
    struct RecordingInjector {
        log: EventLog,
        batch_clicks: bool,
    }

    impl RecordingInjector {
        fn new(log: EventLog) -> Self {
            Self {
                log,
                batch_clicks: false,
            }
        }

        fn batched(log: EventLog) -> Self {
            Self {
                log,
                batch_clicks: true,
            }
        }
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

        fn emit_key_clicks(&mut self, key: Key, count: usize) -> Result<()> {
            if self.batch_clicks {
                self.log
                    .push(RecordedEvent::EmitKeyClickBatch(key.code(), count));
            } else {
                for _ in 0..count {
                    self.emit_key_press(key)?;
                    self.emit_key_release(key)?;
                }
            }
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

    /// Единый настраиваемый мок-контроллер раскладки: записывает переключения
    /// и реально меняет текущую раскладку (verify-поллинг видит применённый
    /// свитч). Заменяет пять прежних моков (recording/flaky/poll-counting/
    /// failing-poll/race-injecting); сценарий включается конструктором.
    struct RecordingLayoutController {
        log: EventLog,
        current: Layout,
        backend: &'static str,
        /// Первые `stuck_switches` свитчей не меняют раскладку (verify T1.4).
        stuck_switches: usize,
        /// Число внешних опросов current_layout (TTL-кэш T3 (a)).
        polls: std::cell::Cell<usize>,
        /// После `fail_after` успешных опросов current_layout отдаёт Err.
        fail_after: Option<usize>,
        /// Счётчик press'ов ридера, инкрементируемый на каждом опросе (K6 (b)).
        race_counter: Option<Arc<AtomicU64>>,
        /// M9: switch_to возвращает ошибку (error-путь хоткея).
        fail_switches: bool,
    }

    impl RecordingLayoutController {
        fn new(log: EventLog) -> Self {
            Self::with_current(log, Layout::EnUs)
        }

        fn with_current(log: EventLog, current: Layout) -> Self {
            Self {
                log,
                current,
                backend: "recording",
                stuck_switches: 0,
                polls: std::cell::Cell::new(0),
                fail_after: None,
                race_counter: None,
                fail_switches: false,
            }
        }

        /// Первые `stuck_switches` переключений «выполняются успешно», но
        /// раскладку не меняют (композитор не применил свитч).
        fn flaky(log: EventLog, stuck_switches: usize, current: Layout) -> Self {
            let mut controller = Self::with_current(log, current);
            controller.backend = "flaky";
            controller.stuck_switches = stuck_switches;
            controller
        }

        /// Контроллер со счётчиком внешних опросов current_layout.
        fn poll_counting(current: Layout) -> Self {
            let mut controller = Self::with_current(EventLog::new(), current);
            controller.backend = "poll-counting";
            controller
        }

        /// Первые `fail_after` опросов `current_layout` успешны, дальше — Err.
        fn failing_poll(current: Layout, fail_after: usize) -> Self {
            let mut controller = Self::with_current(EventLog::new(), current);
            controller.backend = "failing-poll";
            controller.fail_after = Some(fail_after);
            controller
        }

        /// Опрос `current_layout` инкрементирует счётчик press'ов ридера K6 (b).
        fn race(log: EventLog, counter: Arc<AtomicU64>, current: Layout) -> Self {
            let mut controller = Self::with_current(log, current);
            controller.backend = "race-injecting";
            controller.race_counter = Some(counter);
            controller
        }
    }

    impl LayoutController for RecordingLayoutController {
        fn backend_name(&self) -> &'static str {
            self.backend
        }

        fn current_layout(&self) -> Result<Layout> {
            let poll = self.polls.get() + 1;
            self.polls.set(poll);
            if let Some(counter) = &self.race_counter {
                counter.fetch_add(1, Ordering::Release);
            }
            if self.fail_after.is_some_and(|fail_after| poll > fail_after) {
                return Err(anyhow::anyhow!("layout backend unavailable"));
            }
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.log.push(RecordedEvent::SwitchTo(layout.clone()));
            if self.fail_switches {
                return Err(anyhow::anyhow!("layout switch failed"));
            }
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
        let (mut injector, mut controller) = recording_rig(log.clone());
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
            physical_held_keys: None,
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

        fn restore(&self, saved: Option<String>, _our_replacement: &str) {
            self.log.push(RecordedEvent::RestoreClipboard(saved));
        }
    }

    #[test]
    fn replace_selected_text_paste_path_stages_then_switches_then_ctrl_v() {
        // Порядок событий paste-пути —
        // set_clipboard (stage) → switch_layout_verified → батч Ctrl+V,
        // затем асинхронное восстановление старого буфера.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");
        let counter = AtomicU64::new(0);

        replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            counter.load(Ordering::Acquire),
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
    fn selection_paste_aborts_on_press_delta() {
        // K6 (b): ввод, пришедший после замера решения, отменяет paste-путь
        // до Ctrl+V; restore при этом всё равно вызывается (M6).
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");
        let counter = AtomicU64::new(0);
        let press_counter_at_decision = counter.load(Ordering::Acquire);
        counter.fetch_add(1, Ordering::AcqRel);

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            press_counter_at_decision,
            &clipboard,
        );

        let error = result.expect_err("raced paste path must return ReplacementRaced");
        assert!(
            error.is::<ReplacementRaced>(),
            "must be ReplacementRaced, got: {error}"
        );
        let events = log.snapshot();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_V.code()
            )),
            "raced paste path must not inject Ctrl+V: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(Some(
                "старый текст".to_string()
            ))),
            "clipboard restore must still run after raced paste path"
        );
    }

    #[test]
    fn selection_press_during_stage_cancels_before_layout_switch() {
        // M28: press, пришедший во время stage/решения (до переключения
        // раскладки), отменяет paste-путь ДО switch_layout_verified: ни
        // SwitchTo, ни Ctrl+V; буфер восстанавливается в любом исходе.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));
        let clipboard = RacingPasteClipboard {
            inner: FakePasteClipboard::available(log.clone(), "старый текст"),
            counter: counter.clone(),
        };
        let press_counter_at_decision = counter.load(Ordering::Acquire);

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            counter.as_ref(),
            press_counter_at_decision,
            &clipboard,
        );

        let error = result.expect_err("press during stage must cancel the selection paste");
        assert!(
            error.is::<ReplacementRaced>(),
            "must be ReplacementRaced, got: {error}"
        );
        let events = log.snapshot();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(..))),
            "press during stage must cancel before SwitchTo: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_V.code()
            )),
            "press during stage must not inject Ctrl+V: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(Some(
                "старый текст".to_string()
            ))),
            "clipboard restore must still run after a staged race"
        );
    }

    #[test]
    fn selection_queued_batch_press_blocks_paste() {
        // M7: press, уже засчитанный ридером в том же батче после жеста, но
        // ещё не потреблённый бэкенд-циклом (unread_presses() > 0), — гейт
        // гонки selection-пути обязан увидеть его в момент решения: Ctrl+V
        // не инжектируется, исход Raced, буфер восстанавливается.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let counter = Arc::new(AtomicU64::new(0));
        let mut state = RuntimeState::with_focus_tracking(
            Layout::EnUs,
            Arc::new(AtomicBool::new(false)),
            counter.clone(),
            Arc::new(HeldKeys::new()),
        );
        state.doubleshift_selection_reader = || Ok(Some("ghbdtn".to_string()));
        // Один press в очереди: ридер посчитал (physical = 1), цикл ещё не
        // обработал (processed_presses = 0) → unread_presses() == 1.
        counter.fetch_add(1, Ordering::AcqRel);
        assert_eq!(
            state.unread_presses(),
            1,
            "setup: one queued/unprocessed press at decision"
        );
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");

        super::convert_prepared_selection(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            "ghbdtn",
            crate::selected_text::SelectionConversionStrategy::Engine,
            &crate::selected_text::NoopPrimarySelectionStore,
            true,
            &clipboard,
        )
        .expect("raced selection outcome is absorbed by the orchestrator");

        assert_eq!(
            app.lock().stats.raced_replacements,
            1,
            "queued press must produce the Raced outcome"
        );
        let events = log.snapshot();
        assert!(
            events.iter().all(|event| matches!(
                event,
                RecordedEvent::StageClipboard(..) | RecordedEvent::RestoreClipboard(..)
            )),
            "queued press must cancel before switch or Ctrl+V: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_V.code()
            )),
            "queued press must block Ctrl+V: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(Some(
                "старый текст".to_string()
            ))),
            "clipboard restore must still run on raced queued press"
        );
    }

    #[test]
    fn replace_selected_text_per_char_fallback_races_before_typing() {
        // K6 (b)/M28: raced до старта посимвольной печати отменяет
        // fallback-путь до переключения раскладки — ни SwitchTo, ни один
        // символ не инжектируется.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::unavailable(log.clone());
        let counter = AtomicU64::new(0);
        let press_counter_at_decision = counter.load(Ordering::Acquire);
        counter.fetch_add(1, Ordering::AcqRel);

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "привет",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            press_counter_at_decision,
            &clipboard,
        );

        let error = result.expect_err("raced per-char fallback must return ReplacementRaced");
        assert!(
            error.is::<ReplacementRaced>(),
            "must be ReplacementRaced, got: {error}"
        );
        let events = log.snapshot();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RecordedEvent::SwitchTo(..)
            )),
            "raced per-char fallback must cancel before layout switch: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::EmitChar(..))),
            "raced per-char fallback must not emit any character: {events:?}"
        );
    }

    #[test]
    fn replace_selected_text_paste_path_carries_unsupported_characters() {
        // K12a: paste-путь не набирает символы кейстроками — текст любого
        // содержания (например 'π', отсутствующий в KEYMAP) уходит буфером.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard {
            log: log.clone(),
            stage: Ok(None), // буфер был пуст — восстанавливать нечего
        };
        let counter = AtomicU64::new(0);

        replace_selected_text(
            &mut injector,
            &mut controller,
            "пπт",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            counter.load(Ordering::Acquire),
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
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        // Заранее открываем suppress-окно: следующий safe_inject_text подавлен.
        myswitcher_platform::injection::should_inject(&suppressor);
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");
        let counter = AtomicU64::new(0);

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "замена",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            counter.load(Ordering::Acquire),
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
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::unavailable(log.clone());
        let counter = AtomicU64::new(0);

        replace_selected_text(
            &mut injector,
            &mut controller,
            "привет",
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            counter.load(Ordering::Acquire),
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
        // Инъекция: переключение раскладки до любого символа, затем весь
        // перенабор одной пачкой emit_keystrokes (K11/L2), каждый символ
        // ровно один раз, в исходном порядке и целевой раскладкой.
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
        assert_eq!(
            injection_events.len(),
            2,
            "fallback retype must be one batched EmitKeystrokes call after switch"
        );
        let RecordedEvent::EmitKeystrokes(strokes) = &injection_events[1] else {
            panic!(
                "expected one EmitKeystrokes batch, got {:?}",
                injection_events[1]
            );
        };
        let retyped: String = strokes
            .iter()
            .map(|stroke| {
                key_to_char(Layout::Ru, stroke.key, stroke.shift, false)
                    .expect("fallback keystroke must map to target layout char")
            })
            .collect();
        assert_eq!(retyped, "привет");
    }

    #[test]
    fn replace_selected_text_per_char_fallback_bails_before_injection_on_unsupported_char() {
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let suppressor = InjectionSuppressor::new();
        let clipboard = FakePasteClipboard::unavailable(log.clone());
        let counter = AtomicU64::new(0);

        let result = replace_selected_text(
            &mut injector,
            &mut controller,
            "пπт", // 'π' отсутствует в KEYMAP
            Layout::Ru,
            false,
            &suppressor,
            test_timings(),
            &counter,
            counter.load(Ordering::Acquire),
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
        let mut injector = RecordingInjector::new(EventLog::default());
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
        let mut injector = RecordingInjector::new(EventLog::default());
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
        let mut injector = RecordingInjector::new(EventLog::default());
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
    fn mouse_drag_motion_neither_cancels_pending_nor_forwards_and_feeds_tracker() {
        // X5-инварианты MouseDragMotion на уровне handle_event:
        // (a) не отменяет отложенную с границы замену (event_moves_cursor
        //     для drag — false; отменяет только зажавший press);
        // (b) не пересылается инжектору (всегда Ok(false), forward_event —
        //     no-op), мышь никогда не воспроизводится;
        // (c) кормит трекер жеста выделения: после press+motion release
        //     признаёт drag и ставит маркер свежести выделения.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Press заводит трекер жеста (held = Left) до отложенной замены:
        // сам press курсор двигает и pending отменил бы — он идёт первым.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
        )
        .expect("mouse press must be handled");
        assert_eq!(
            state.selection_gesture.held,
            Some(MouseButton::Left),
            "press must arm the selection-gesture tracker"
        );

        // Граница с непрочитанными press'ами — замена уходит в pending.
        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(
            state.pending_replacement.is_some(),
            "setup: boundary replacement must be deferred"
        );
        let log_before = log.snapshot();

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MouseDragMotion {
                button: MouseButton::Left,
            },
        )
        .expect("drag motion must be handled");

        assert!(
            !should_forward,
            "(b) drag motion must never be forwarded to the injector"
        );
        assert!(
            state.pending_replacement.is_some(),
            "(a) drag motion must not cancel the pending deferred replacement"
        );
        assert_eq!(
            log.snapshot(),
            log_before,
            "(b) drag motion must not reach the injector at all"
        );
        assert!(
            state.selection_gesture.moved,
            "(c) drag motion must feed the selection-gesture tracker"
        );

        // Прямой forward_event на drag — тоже no-op (мышь не replay'ится).
        super::forward_event(
            &mut injector,
            PlatformInputEvent::MouseDragMotion {
                button: MouseButton::Left,
            },
        )
        .expect("forward_event on drag motion must be a no-op");
        assert_eq!(log.snapshot(), log_before);

        // Отпускание после motion признаётся настоящим drag'ом (c):
        // маркер свежести выделения поставлен, pending по-прежнему жив.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        )
        .expect("mouse release must be handled");
        assert!(
            state.mouse_drag_end.is_some(),
            "(c) release after drag motion must mark the selection gesture"
        );
        assert!(
            state.pending_replacement.is_some(),
            "(a) the release closing the drag must not cancel the pending replacement either"
        );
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
        type_ghbdtn(app, controller, injector, state);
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

    /// D15: аномальное решение Replace без payload не роняет обработку
    /// события и не теряет слово: граница завершает слово оригиналом,
    /// буфер токена очищается, инъекция не выполняется.
    #[test]
    fn d15_lookup_failure_keeps_word() {
        use myswitcher_core::{Decision, DecisionAction, DecisionReason};

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        app.lock().forced_decision = Some(Decision {
            action: DecisionAction::Replace,
            replacement: None,
            target_layout: Some(Layout::Ru),
            confidence: 1.0,
            reasons: vec![DecisionReason::LayoutMapped],
            details: "forced Replace without replacement payload".to_string(),
            explanation: None,
        });

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);

        assert!(
            log.snapshot().is_empty(),
            "missing replacement payload must not inject anything"
        );
        assert_eq!(app.lock().stats.corrected_words, 0);
        assert!(state.token.is_empty());
        let completed = state
            .completed_word
            .as_ref()
            .expect("the word must be kept as completed word");
        assert_eq!(completed.on_screen, "ghbdtn");
        assert_eq!(completed.token_layout, Layout::EnUs);
        assert_eq!(completed.boundary, Some('\n'));
    }

    #[test]
    fn enter_boundary_triggers_auto_replace_and_reinjects_newline_last() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        // Общий журнал инжектора и контроллера — проверяем порядок операций.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // «абажур», набранное в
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
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // «абажур», набранное в EN — клавиши
        // f , f ; e h. Раньше is_boundary резал токен по ',' и ';' и слово
        // целиком никогда не доходило до конвертации. Теперь граница
        // определяется по клавише, токен «f,f;eh» доезжает до Enter целиком
        // и конвертируется РОВНО ОДНОЙ заменой в «абажур» (пара парного
        // словаря; гард движка по цельным словам многосегментные осколки не
        // блокирует — см. pair_guard_reaches_multi_segment_shards
        // в myswitcher-core).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        let mut injector = RecordingInjector::new(EventLog::default());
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
        let mut injector = RecordingInjector::new(EventLog::default());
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
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // Ровно набор Caramba (15 VK) сбрасывает токен. KEY_ESC вне набора
        // Caramba, но сохранён явно (проектное решение): ESC тоже завершает
        // слово.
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
            let mut injector = RecordingInjector::new(EventLog::default());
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
        let mut injector = RecordingInjector::new(EventLog::default());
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

    fn trailing_hyphen_is_sliced_from_finalized_word() {
        // 'ghbdtn-' + пробел → конвертируется
        // 'ghbdtn' → 'привет'; дефис остаётся на экране за заменой:
        // 'ghbdtn- ' → 'привет- '.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    /// набор последовательности клавиш через handle_event (как в
    /// trailing_hyphen_is_sliced_from_finalized_word, но для произвольных ключей).
    fn type_key_sequence(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        keys: &[Key],
    ) {
        for &key in keys {
            handle_event(
                app.clone(),
                controller,
                injector,
                state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("handle_event failed");
        }
    }

    fn gf01_split_trailing_glued_punct_peels_only_in_enus() {
        assert_eq!(
            split_trailing_glued_punct("ghbdtn,", Layout::EnUs),
            ("ghbdtn", ",")
        );
        assert_eq!(
            split_trailing_glued_punct("vbh.,;", Layout::EnUs),
            ("vbh", ".,;")
        );
        assert_eq!(
            split_trailing_glued_punct("ghbdtn", Layout::EnUs),
            ("ghbdtn", "")
        );
        // RU: «ю» с клавиши DOT — буква слова, не приклеенная пунктуация.
        assert_eq!(
            split_trailing_glued_punct("руддщю", Layout::Ru),
            ("руддщю", "")
        );
        assert_eq!(split_trailing_glued_punct("", Layout::EnUs), ("", ""));
    }

    fn gf01_glued_comma_word_converts_prefix_at_boundary() {
        // «ghbdtn,» + пробел: целое слово с запятой не конвертируется,
        // префикс «ghbdtn» — да; запятая возвращается за заменой.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_B,
                Key::KEY_D,
                Key::KEY_T,
                Key::KEY_N,
                Key::KEY_COMMA,
                Key::KEY_SPACE,
            ],
        );

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "prefix must be converted after the whole glued token is rejected"
        );
        // Стирается весь токен «ghbdtn,» (7) + граница: 8 backspace.
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 8);
        assert_eq!(
            emitted_chars(&events),
            "привет, ".chars().collect::<Vec<char>>()
        );
        assert!(state.token.is_empty());
    }

    fn gf01_short_glued_prefix_converts_at_boundary() {
        // «vbh,» + пробел → «мир,»: префикс «vbh» выше минимального порога.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[Key::KEY_V, Key::KEY_B, Key::KEY_H, Key::KEY_COMMA, Key::KEY_SPACE],
        );

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "prefix «vbh» must convert to «мир»"
        );
        assert_eq!(
            emitted_chars(&events),
            "мир, ".chars().collect::<Vec<char>>()
        );
    }

    fn gf01_too_short_glued_prefix_is_not_injected() {
        // «lf,» + пробел: префикс «lf» ниже минимальной длины — ни целое
        // слово, ни префикс не конвертируются, инъекции нет вовсе.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[Key::KEY_L, Key::KEY_F, Key::KEY_COMMA, Key::KEY_SPACE],
        );

        assert!(
            log.snapshot().is_empty(),
            "no injection for below-minimum-length prefix"
        );
        assert!(state.token.is_empty());
    }

    fn gf01_pair_token_still_converts_as_whole() {
        // «f,f;eh» + пробел → «абажур»: целое слово пробуется первым и
        // конвертируется как есть, peel префикса не нужен.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_F,
                Key::KEY_COMMA,
                Key::KEY_F,
                Key::KEY_SEMICOLON,
                Key::KEY_E,
                Key::KEY_H,
                Key::KEY_SPACE,
            ],
        );

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "whole pair token must convert first"
        );
        assert_eq!(
            emitted_chars(&events),
            "абажур ".chars().collect::<Vec<char>>()
        );
    }

    /// второй тап DoubleShift через handle_event.
    fn double_shift_gesture(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        shift_tap(app, controller, injector, state, Duration::from_millis(2));
        thread::sleep(Duration::from_millis(2));
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press must be handled");
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");
    }

    fn gf01_doubleshift_on_glued_comma_converts_prefix_only() {
        // DoubleShift по «ghbdtn,»: force_relayout не должен перекладывать
        // запятую в «б» — конвертируется префикс, запятая за заменой.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_B,
                Key::KEY_D,
                Key::KEY_T,
                Key::KEY_N,
                Key::KEY_COMMA,
            ],
        );
        assert_eq!(state.token, "ghbdtn,");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "DoubleShift must convert the glued token's prefix"
        );
        // Стирается весь токен «ghbdtn,» — 7 backspace, границы нет.
        assert_eq!(count_backspace_clicks(&events), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет,".chars().collect::<Vec<char>>()
        );
        // X2: токен после конвертации — инжектированный текст.
        assert_eq!(state.token, "привет,");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    fn x2_double_shift_toggle_preserves_glued_suffix() {
        // обратный тогл несёт приклеенную
        // пунктуацию: «ghbdtn,» → «привет,» → второй жест → «ghbdtn,».
        // Суффикс обязан пережить и обратную force-перекладку.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_B,
                Key::KEY_D,
                Key::KEY_T,
                Key::KEY_N,
                Key::KEY_COMMA,
            ],
        );
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "привет,");
        assert_eq!(state.token_layout, Layout::Ru);
        let first_len = log.snapshot().len();

        // Пауза > окна подавления инжектора — как в
        // x2_double_shift_twice_toggles_word_back_and_forth.
        thread::sleep(Duration::from_millis(200));
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let second_events: Vec<_> = log.snapshot().into_iter().skip(first_len).collect();
        assert_eq!(
            second_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::EnUs)),
            "second DoubleShift must switch back to EnUs"
        );
        // Стирается весь токен «привет,» — 7 backspace.
        assert_eq!(count_backspace_clicks(&second_events), 7);
        let second_chars: Vec<char> = second_events
            .iter()
            .flat_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => strokes
                    .iter()
                    .filter_map(|stroke| {
                        key_to_char(Layout::EnUs, stroke.key, stroke.shift, false)
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(second_chars, "ghbdtn,".chars().collect::<Vec<char>>());
        assert_eq!(state.token, "ghbdtn,");
        assert_eq!(state.token_layout, Layout::EnUs);
    }

    fn gf01_doubleshift_on_ru_token_with_dot_letter_converts_whole() {
        // «руддщю» набрано в RU («ю» — клавиша DOT): peel не применяется,
        // целое слово перекладывается в EN: «руддщю» → "hello.".
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::Ru);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        controller.current = Layout::Ru;

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_H,
                Key::KEY_E,
                Key::KEY_L,
                Key::KEY_L,
                Key::KEY_O,
                Key::KEY_DOT,
            ],
        );
        assert_eq!(state.token, "руддщю");
        assert_eq!(state.token_layout, Layout::Ru);

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::EnUs)),
            "RU token must convert whole to EnUs"
        );
        assert_eq!(count_backspace_clicks(&events), 6);
        // emitted_chars маппит кейстроки через RU; для EN-цели — EnUs сами.
        let emitted: Vec<char> = events
            .iter()
            .flat_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => strokes
                    .iter()
                    .filter_map(|stroke| {
                        key_to_char(Layout::EnUs, stroke.key, stroke.shift, false)
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(emitted, "hello.".chars().collect::<Vec<_>>());
        assert_eq!(state.token, "hello.");
        assert_eq!(state.token_layout, Layout::EnUs);
    }

    fn gf01_doubleshift_on_short_glued_comma_converts_prefix() {
        // DoubleShift по «vbh,» → «мир,».
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[Key::KEY_V, Key::KEY_B, Key::KEY_H, Key::KEY_COMMA],
        );
        assert_eq!(state.token, "vbh,");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "DoubleShift must convert the short glued prefix"
        );
        assert_eq!(
            emitted_chars(&events),
            "мир,".chars().collect::<Vec<char>>()
        );
        assert_eq!(state.token, "мир,");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    fn gf01_doubleshift_on_punctuation_only_token_converts_whole_token() {
        // токен из одной приклеенной пунктуации (",,,") не
        // имеет префикса — снимать нечего, и форс перекладывает его целиком,
        // как до волны (",,," → «ббб»), а не молча теряет слово.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[Key::KEY_COMMA, Key::KEY_COMMA, Key::KEY_COMMA],
        );
        assert_eq!(state.token, ",,,");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "DoubleShift must relayout a punctuation-only token as a whole"
        );
        assert_eq!(
            emitted_chars(&events),
            "ббб".chars().collect::<Vec<char>>()
        );
    }

    fn k2_word_ending_yu_doubleshift_converts_whole_word() {
        // F2: «ghj,e.» — точка в EN даёт «ю» в RU, это буква слова, а не
        // приклеенная пунктуация: DoubleShift конвертирует «пробую» целиком.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_J,
                Key::KEY_COMMA,
                Key::KEY_E,
                Key::KEY_DOT,
            ],
        );
        assert_eq!(state.token, "ghj,e.");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "DoubleShift must convert the whole word ending in DOT"
        );
        assert_eq!(count_backspace_clicks(&events), 6);
        assert_eq!(
            emitted_chars(&events),
            "пробую".chars().collect::<Vec<char>>()
        );
        assert_eq!(state.token, "пробую");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    fn k2_word_ending_be_doubleshift_converts_whole_word() {
        // F2: «xnj,» — запятая в EN даёт «б» в RU; force-путь не снимает её:
        // «чтоб» целиком.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[Key::KEY_X, Key::KEY_N, Key::KEY_J, Key::KEY_COMMA],
        );
        assert_eq!(state.token, "xnj,");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "DoubleShift must convert the whole word ending in COMMA"
        );
        assert_eq!(count_backspace_clicks(&events), 4);
        assert_eq!(
            emitted_chars(&events),
            "чтоб".chars().collect::<Vec<char>>()
        );
        assert_eq!(state.token, "чтоб");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    /// L3: отправка одного события через handle_event для клавиатурных
    /// selection-тестов.
    fn send_test_event(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        event: PlatformInputEvent,
    ) {
        handle_event(app.clone(), controller, injector, state, event)
            .expect("test event must be handled");
    }

    fn keyboard_shift_arrow_selection_then_doubleshift_reads_selection() {
        // L3: Shift+Right — явное клавиатурное выделение: маркер свежести
        // ставится без старения от набора, DoubleShift идёт selection-путём.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        send_test_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        );
        send_test_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_RIGHT,
            },
        );
        send_test_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_RIGHT,
            },
        );
        send_test_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        );
        assert!(
            state.mouse_drag_end.is_some(),
            "Shift+Right must arm the selection freshness marker"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            1,
            "keyboard selection must go through the ConvertSelection path"
        );
        assert!(
            log.snapshot().is_empty(),
            "selection path must not convert the typed word"
        );
        assert!(state.token.is_empty());
        assert!(
            state.mouse_drag_end.is_none(),
            "DoubleShift selection path must spend the freshness marker"
        );
    }

    fn keyboard_shift_selection_keys_matrix() {
        // L3: Shift+Left/Right/Up/Down/Home/End/PgUp/PgDn — все расширяют
        // выделение и ставят маркер; DoubleShift читает primary selection.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        for key in [
            Key::KEY_LEFT,
            Key::KEY_RIGHT,
            Key::KEY_UP,
            Key::KEY_DOWN,
            Key::KEY_HOME,
            Key::KEY_END,
            Key::KEY_PAGEUP,
            Key::KEY_PAGEDOWN,
        ] {
            let mut state = RuntimeState::new(Layout::EnUs);
            digits_route_hits_reset();
            state.doubleshift_selection_reader = selection_reader_digits_counting;
            let log = EventLog::default();
            let (mut injector, mut controller) = recording_rig(log.clone());

            send_test_event(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress {
                    key: Key::KEY_LEFTSHIFT,
                },
            );
            send_test_event(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            );
            send_test_event(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyRelease { key },
            );
            send_test_event(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyRelease {
                    key: Key::KEY_LEFTSHIFT,
                },
            );
            assert!(
                state.mouse_drag_end.is_some(),
                "Shift+{key:?} must arm the selection marker"
            );

            double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
            assert_eq!(
                digits_route_hits(),
                1,
                "Shift+{key:?} then DoubleShift must read the selection"
            );
        }
    }

    fn keyboard_shift_selection_plain_arrow_invalidates_marker() {
        // L3/X5: стрелка без Shift — обычная навигация (не выделение):
        // она состаривает маркер, и DoubleShift selection не читает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFT,
            },
        ] {
            send_test_event(&app, &mut controller, &mut injector, &mut state, event);
        }

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            digits_route_hits(),
            0,
            "plain arrow without Shift must invalidate the keyboard selection marker"
        );
    }

    fn plain_typing_after_keyboard_selection_invalidates() {
        // L3/X5: обычное нажатие клавиши после Shift-выделения состаривает
        // маркер — primary selection уже может быть чужим.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease { key: Key::KEY_A },
        ] {
            send_test_event(&app, &mut controller, &mut injector, &mut state, event);
        }

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            digits_route_hits(),
            0,
            "plain typing after keyboard selection must invalidate the marker"
        );
    }

    fn ctrl_a_selection_then_doubleshift_reads_selection() {
        // L3: Ctrl+A — явное выделение всего текста: маркер ставится, жест
        // уходит в ConvertSelection-путь.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTCTRL,
            },
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTCTRL,
            },
        ] {
            send_test_event(&app, &mut controller, &mut injector, &mut state, event);
        }
        assert!(
            state.mouse_drag_end.is_some(),
            "Ctrl+A must arm the selection freshness marker"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            digits_route_hits(),
            1,
            "Ctrl+A then DoubleShift must read the selection"
        );
        assert!(log.snapshot().is_empty());
        assert!(state.mouse_drag_end.is_none());
    }

    fn token_without_trailing_hyphen_keeps_plain_boundary_behavior() {
        // Контроль к (b): без дефиса поведение прежнее — 6 + граница = 7
        // backspace, перенабор 'привет '.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_enter(&app, &mut controller, &mut injector, &mut state);
        // (enter — граница: 'ghbdtn\n' → 'привет\n')
        let events = log.snapshot();
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет\n".chars().collect::<Vec<char>>()
        );
    }

    fn token_of_only_hyphen_is_dropped_without_conversion() {
        // Токен из одних дефисов слова не содержит: конвертировать нечего,
        // инъекции нет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_converts_word_sliced_of_trailing_hyphen() {
        // (b) на ручном пути: DoubleShift после 'ghbdtn-' конвертирует
        // 'ghbdtn' → 'привет', дефис остаётся: 'привет-'.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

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
        // X2: инжектированный текст — новый токен (с прекрасным дефисом).
        assert_eq!(state.token, "привет-");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    // --- T1.6 (c): сброс токена при внешней смене раскладки -----------------

    fn mid_token_external_layout_change_resets_token() {
        // системный свитч мимо демона в середине
        // слова делает слово набранным в двух раскладках — токен сбрасывается,
        // клавиша переадресуется приложению, инъекции нет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    /// при свежем TTL-кэше sync_layout не выполняет
    /// внешний вызов current_layout (DBus/gsettings-спавн не на каждое нажатие
    /// буквы); Cached не трогает и состояние приложения. Force опрашивает
    /// контроллер всегда и обновляет кэш фактической раскладкой.
    fn sync_layout_with_fresh_cache_skips_external_poll() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut controller = RecordingLayoutController::poll_counting(Layout::EnUs);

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

    /// по истечении TTL кэш больше не отвечает —
    /// Cached выполняет реальный опрос, кэш и active_layout обновляются.
    fn sync_layout_repolls_after_cache_ttl_expiry() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut controller = RecordingLayoutController::poll_counting(Layout::EnUs);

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

    /// Ошибка опроса: sync_layout возвращает LayoutError с именем бэкенда,
    /// кэш НЕ заполняется fallback'ом, active_layout не трогается.
    fn sync_layout_error_never_caches_fallback() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        app.lock().active_layout = Layout::Ru;

        let mut state = RuntimeState::new(Layout::EnUs);
        let mut controller = RecordingLayoutController::failing_poll(Layout::EnUs, 0);

        let error = sync_layout(&mut state, &mut controller, &app, LayoutPollMode::Force)
            .expect_err("failed poll must surface as LayoutError");
        assert!(
            error.to_string().contains("failing-poll"),
            "LayoutError must carry the backend name, got: {error}"
        );
        assert!(
            state.fresh_cached_layout().is_none(),
            "fallback must never be cached as a poll result"
        );
        assert_eq!(
            app.lock().active_layout,
            Layout::Ru,
            "failed poll must not overwrite active_layout"
        );
    }

    /// M5: ошибка Force-опроса на границе слова: замена отменена (ни
    /// инъекции, ни смены раскладки), токен СБРОШЕН — старый буфер не должен
    /// склеиваться со следующим словом и ломать backspace/замену; ошибка
    /// видна в last_error с префиксом layout:.
    fn layout_error_at_boundary_aborts_replacement_and_resets_token() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        // Первый опрос (начало токена) успешен и заполняет TTL-кэш; буквы
        // идут из кэша; Force-опрос границы — второй — падает.
        let mut controller = RecordingLayoutController::failing_poll(Layout::EnUs, 1);

        for key in [Key::KEY_G, Key::KEY_H, Key::KEY_B, Key::KEY_D] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("letter press must be handled");
        }
        assert_eq!(state.token, "ghbd");

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_SPACE },
        )
        .expect("boundary press must be handled despite the layout error");
        assert!(should_forward, "the boundary key must be forwarded");
        assert!(
            state.token.is_empty(),
            "layout error at a boundary must reset the token buffer"
        );
        assert!(
            state.completed_word.is_none(),
            "no stale completed-word record may survive the failed boundary"
        );
        assert!(
            log.snapshot().is_empty(),
            "no replacement may be injected on an unconfirmed layout"
        );
        {
            let guard = app.lock();
            assert_eq!(guard.active_layout, Layout::EnUs);
            assert!(
                guard
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("layout:")),
                "layout failure must be visible in last_error, got: {:?}",
                guard.last_error
            );
        }

        // M5-регрессия: следующее слово начинается с чистого буфера (и при
        // успешном опросе конвертируется без старых символов/лишних backspace).
        controller.fail_after = None;
        for key in [Key::KEY_V, Key::KEY_B, Key::KEY_H] {
            handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("next word letter press must be handled");
        }
        assert_eq!(
            state.token, "vbh",
            "next word must not inherit the pre-boundary token"
        );
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_SPACE },
        )
        .expect("next boundary must be handled");
        assert!(state.token.is_empty());
        let guard = app.lock();
        assert_eq!(guard.stats.corrected_words, 1);
        assert_eq!(guard.active_layout, Layout::Ru);
    }

    /// Ошибка опроса посреди токена: токен сбрасывается (safe default —
    /// решения по неизвестной раскладке нет), ошибка видна в last_error.
    fn layout_error_mid_token_clears_token() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller = RecordingLayoutController::failing_poll(Layout::EnUs, 1);

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_G },
        )
        .expect("first letter must be handled");
        assert_eq!(state.token, "g");

        // Кэш состарен: следующая буква обязана опросить бэкенд — и падает.
        state.expire_layout_cache();
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_H },
        )
        .expect("mid-token press must be handled despite the layout error");
        assert!(should_forward);
        assert!(
            state.token.is_empty(),
            "layout error mid-token must clear the token"
        );
        assert!(log.snapshot().is_empty());
        let guard = app.lock();
        assert!(
            guard
                .last_error
                .as_deref()
                .is_some_and(|error| error.starts_with("layout:")),
            "layout failure must be visible in last_error, got: {:?}",
            guard.last_error
        );
    }

    /// Успешный путь неизменен: при рабочем контроллере граница по-прежнему
    /// переопрошивает раскладку и выполняет автозамену.
    fn layout_poll_success_path_unchanged() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller = RecordingLayoutController::failing_poll(Layout::EnUs, usize::MAX);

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
            .expect("letter press must be handled");
        }
        assert_eq!(state.token, "ghbdtn");

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_SPACE },
        )
        .expect("boundary press must be handled");

        assert!(state.token.is_empty());
        // Контроллер failing_poll пишет в собственный журнал, не в общий лог
        // инжектора — успешность пути проверяем по фактически инжектированной
        // замене и терминальному Applied-состоянию ниже.
        assert_eq!(
            emitted_chars(&log.snapshot()),
            "привет ".chars().collect::<Vec<char>>(),
            "successful poll must keep the auto-replacement path intact"
        );
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert_eq!(app.lock().stats.corrected_words, 1);
    }

    /// T3 (a): на границе слова раскладка переопросится ВСЕГДА (Force) — даже
    /// при свежем кэше, который буквенный путь продолжает обслуживать. Внешний
    /// системный свитч внутри TTL-окна пойман перед принятием решения о
    /// Replace: токен сбрасывается, замены нет (гейт T1.6 (c) на дорогом пути).
    fn boundary_forced_layout_poll_resets_token_on_external_change() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
    /// дедлайна: при неуспехе композитор долбится реже.
    fn verify_poll_delay_grows_from_10_to_50_ms_and_caps() {
        assert_eq!(verify_poll_delay(0), Duration::from_millis(10));
        assert_eq!(verify_poll_delay(1), Duration::from_millis(25));
        assert_eq!(verify_poll_delay(2), Duration::from_millis(50));
        assert_eq!(verify_poll_delay(3), Duration::from_millis(50));
        assert_eq!(verify_poll_delay(10), Duration::from_millis(50));
    }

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

    fn replace_last_token_zero_prefix_erases_whole_token() {
        // ghbdtn → привет: общий префикс пуст (0), стираются все 6 символов,
        // перенабирается слово целиком.
        let events = run_replace_last_token("ghbdtn", None, "привет");

        let erasure = erasure_phase(&events);
        assert_eq!(count_backspace_clicks(erasure), 6);
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
    }

    fn replace_last_token_boundary_shares_prefix_accounting() {
        // «привvт » → «привет »: граница входит в сравнение наравне с токеном,
        // отдельного «+1 backspace» для неё больше нет: (6 + 1) − 4 = 3 клика
        // («vт» и пробел), перенабор — «ет ».
        let events = run_replace_last_token("привvт", Some(' '), "привет");

        let erasure = erasure_phase(&events);
        assert_eq!(count_backspace_clicks(erasure), 3);
        assert_eq!(emitted_chars(&events), vec!['е', 'т', ' ']);
    }

    fn replace_last_token_sends_no_backspaces_when_old_is_prefix_of_new() {
        // «прив» → «привет»: старое слово целиком — общий префикс (4),
        // стирать нечего (0 backspace), вводится только хвост «ет».
        let events = run_replace_last_token("прив", None, "привет");

        assert_eq!(count_backspace_clicks(&events), 0);
        assert_eq!(emitted_chars(&events), vec!['е', 'т']);
    }

    fn replace_last_token_retypes_nothing_when_new_is_prefix_of_old() {
        // «спасибо» → «спа»: новый текст — префикс старого (префикс 3), хвост
        // нового пуст: только стирание, 7 − 3 = 4 backspace, без ввода.
        let events = run_replace_last_token("спасибо", None, "спа");

        assert_eq!(count_backspace_clicks(&events), 4);
        assert!(emitted_chars(&events).is_empty());
    }

    // --- K12c: LED-факт CapsLock для инъекции замены ------------------------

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

    fn boundary_replacement_injects_with_led_fact_not_tracked_caps() {
        // tracked=false, LED-факт Some(true) —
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
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn verify_retry_performs_replacement_when_first_switch_does_not_apply() {
        // Первый switch_to не меняет раскладку, повторный — меняет: замена
        // выполняется.
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller = RecordingLayoutController::flaky(log.clone(), 1, Layout::EnUs);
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
            physical_held_keys: None,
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

    fn verify_exhaustion_cancels_replacement_without_any_injection() {
        // Раскладка не применяется ни при одной попытке: замена отменяется —
        // ни backspace, ни символы не инжектируются.
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller = RecordingLayoutController::flaky(log.clone(), 10, Layout::EnUs);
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
            physical_held_keys: None,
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
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller = RecordingLayoutController::flaky(log.clone(), 10, Layout::EnUs);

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

    fn check_double_shift_phase_mapping_and_default_boundaries() {
        // Фазы: нажатие заводит тап, автоповтор игнорируется, отпускание не
        // срабатывает, второй тап в окне на нажатии лишь откладывает жест —
        // срабатывание на отпускании второго тапа (T2).
        let timings = SplitShiftTimings::from_config(&HotkeyTimings::default());
        let base = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);

        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Press, at(base, 0), &timings),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Repeat, at(base, 30), &timings),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Release, at(base, 50), &timings),
            DoubleShiftCheck::Ignore
        );
        // Пауза 100 мс (min_gap из дефолтного конфига) — второй тап нажат;
        // жест срабатывает на его отпускании (удержание 50 мс < hold_cancel).
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Press, at(base, 150), &timings),
            DoubleShiftCheck::SecondTapPending
        );
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Release, at(base, 200), &timings),
            DoubleShiftCheck::Fired
        );
    }

    fn check_double_shift_honours_configured_hold_cancel() {
        // Удержание 750 мс (hold_cancel из дефолтного конфига) отменяет жест:
        // следующий тап не срабатывает как второй.
        let timings = SplitShiftTimings::from_config(&HotkeyTimings::default());
        let base = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);

        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Press, at(base, 0), &timings),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Release, at(base, 750), &timings),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            state.check_double_shift(ShiftSide::Left, KeyPhase::Press, at(base, 850), &timings),
            DoubleShiftCheck::Ignore,
            "a 750 ms hold must cancel the gesture"
        );
    }

    fn double_shift_converts_last_word_within_configured_window() {
        // жест срабатывает, тайминги берутся из
        // конфига (окно 5000 мс, min_gap 1 мс), и — главное — тапы Shift не
        // сбрасывают буфер токена, поэтому конвертируется слово 'ghbdtn'.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // Отпускание второго тапа срабатывает: T2 — жест завершается на нём.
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
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    #[test]
    fn x2_double_shift_twice_toggles_word_back_and_forth() {
        // X2: первый DoubleShift конвертирует «ghbdtn» → «привет», и
        // инжектированный текст остаётся токеном в новой раскладке —
        // второй жест конвертирует его обратно в «ghbdtn» (EnUs), а не
        // упирается в пустой буфер.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);

        let double_shift = |app: &Arc<Mutex<DaemonApp>>,
                            controller: &mut RecordingLayoutController,
                            injector: &mut RecordingInjector,
                            state: &mut RuntimeState| {
            shift_tap(app, controller, injector, state, Duration::from_millis(2));
            thread::sleep(Duration::from_millis(2));
            handle_event(
                app.clone(),
                controller,
                injector,
                state,
                PlatformInputEvent::KeyPress {
                    key: Key::KEY_LEFTSHIFT,
                },
            )
            .expect("second tap press must be handled");
            handle_event(
                app.clone(),
                controller,
                injector,
                state,
                PlatformInputEvent::KeyRelease {
                    key: Key::KEY_LEFTSHIFT,
                },
            )
            .expect("second tap release must be handled");
        };

        double_shift(&app, &mut controller, &mut injector, &mut state);
        let first_events = log.snapshot();
        assert_eq!(
            first_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru))
        );
        assert_eq!(
            emitted_chars(&first_events),
            "привет".chars().collect::<Vec<_>>()
        );
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        let first_len = first_events.len();

        // Пауза > окна подавления инжектора (100 мс): второй жест в тесте
        // идёт сразу за первым, и без паузы инъекция была бы Suppressed —
        // живой пользователь вторым жестом всё равно позже этого окна.
        thread::sleep(Duration::from_millis(200));
        double_shift(&app, &mut controller, &mut injector, &mut state);
        let second_events: Vec<_> = log.snapshot().into_iter().skip(first_len).collect();
        assert_eq!(
            second_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::EnUs)),
            "second DoubleShift must switch back to EnUs"
        );
        // emitted_chars маппит кейстроки через RU (хелпер рассчитан на
        // конвертации в RU); для обратной в EN маппим через EnUs сами.
        let second_chars: Vec<char> = second_events
            .iter()
            .flat_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => strokes
                    .iter()
                    .filter_map(|stroke| {
                        key_to_char(Layout::EnUs, stroke.key, stroke.shift, false)
                    })
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(second_chars, "ghbdtn".chars().collect::<Vec<_>>());
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
    }

    fn toggle_back_respects_app_guard() {
        // X2: контекст окна остаётся при инжектированном токене, поэтому
        // toggle-back (второй DoubleShift) получает тот же app/window-контекст,
        // что и первая конвертация, и уважает исключения приложений: приложение
        // из exception-списка не конвертируется обратно.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Первая конвертация идёт в окне konsole (до добавления в исключения).
        state.token_window = Some(window_context(Some("konsole"), Some("konsole")));

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let first_events = log.snapshot();
        assert_eq!(
            emitted_chars(&first_events),
            "привет".chars().collect::<Vec<_>>()
        );
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert!(
            state.token_window.is_some(),
            "X2 must keep the window context attached to the replacement token"
        );
        let first_len = first_events.len();

        // Приложение теперь в списке исключений (например, reload конфига):
        // toggle-back обязан применить тот же guard, что и первая конвертация.
        app.lock()
            .engine
            .exceptions
            .apps
            .push("konsole".to_string());

        thread::sleep(Duration::from_millis(200));
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let second_events: Vec<_> = log.snapshot().into_iter().skip(first_len).collect();
        assert!(
            second_events.is_empty(),
            "app on the exception list must not convert on toggle-back: {second_events:?}"
        );
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    fn double_shift_second_tap_outside_configured_window_is_ignored() {
        // Окно из конфига (50 мс) истекло: пауза >= 80 мс между тапами не
        // срабатывает, токен сохраняется (тапы Shift его не сбрасывают).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_window_ms = 50;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_taps_faster_than_configured_min_gap_are_ignored() {
        // min_gap из конфига (2000 мс): пауза ~2 мс между тапами — дребезг,
        // жест не срабатывает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_min_gap_ms = 2000;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_hold_longer_than_configured_limit_cancels_gesture() {
        // hold_cancel из конфига (1 мс): удержание ~2 мс — уже не тап,
        // последующее нажатие начинает новую последовательность.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_hold_cancel_ms = 1;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_other_key_between_taps_cancels_gesture() {
        // чужая клавиша между тапами отменяет жест
        // (дефолтный конфиг; пауз нет, так что без отмены нажатия были бы
        // отсечены min_gap — проверяем именно отмену чужой клавишей).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_flag_off_disables_the_gesture() {
        // features.double_shift_enabled = false — жест
        // не трекается вовсе: та же последовательность тапов Shift, что
        // конвертирует слово при включённом флаге, ничего не делает.
        // Shift ведёт себя как обычный модификатор: токен сохраняется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.features.double_shift_enabled = false;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    #[test]
    fn doubleshift_fires_on_release_not_press() {
        // T2: жест срабатывает на отпускании второго тапа, а не на нажатии:
        // между нажатием и отпусканием второго тапа вывода конвертации нет,
        // конвертация появляется только на отпускании.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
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
            "no conversion output may appear between the second press and its release"
        );
        assert_eq!(
            state.token, "ghbdtn",
            "the second tap press must not convert or reset the token"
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
        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "the conversion must trigger on the second tap release"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);

        // Удержание второго тапа не меньше hold_cancel отменяет жест (та же
        // граница, что и для первого тапа): отпускание не срабатывает.
        let timings = SplitShiftTimings::from_config(&HotkeyTimings::default());
        let base = Instant::now();
        let mut held_state = RuntimeState::new(Layout::EnUs);
        assert_eq!(
            held_state.check_double_shift(ShiftSide::Left, KeyPhase::Press, at(base, 0), &timings),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            held_state.check_double_shift(
                ShiftSide::Left,
                KeyPhase::Release,
                at(base, 50),
                &timings
            ),
            DoubleShiftCheck::Ignore
        );
        assert_eq!(
            held_state.check_double_shift(
                ShiftSide::Left,
                KeyPhase::Press,
                at(base, 150),
                &timings
            ),
            DoubleShiftCheck::SecondTapPending
        );
        assert_eq!(
            held_state.check_double_shift(
                ShiftSide::Left,
                KeyPhase::Release,
                at(base, 900),
                &timings
            ),
            DoubleShiftCheck::Cancelled,
            "holding the second tap beyond hold_cancel must cancel the gesture"
        );
    }

    #[test]
    fn doubleshift_lowercase_source_stays_lowercase() {
        // T2: пассивный захват — композитор видит физический Shift, пока он
        // зажат. Жест срабатывает на отпускании второго тапа (Shift уже
        // отпущен), поэтому слово в нижнем регистре «ghbdtn» конвертируется
        // в нижнее «привет», а не в «ПРИВЕТ».
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = true;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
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
            state.modifiers.shift(),
            "the second tap is still physically held after its press"
        );
        assert!(
            log.snapshot().is_empty(),
            "no conversion while Shift is still held down"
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
        assert!(
            !state.modifiers.shift(),
            "Shift must be physically released when the gesture fires"
        );
        let events = log.snapshot();
        assert_eq!(
            emitted_chars(&events),
            "привет".chars().collect::<Vec<_>>(),
            "a lowercase source word must convert to lowercase"
        );
        let all_strokes_unshifted = events.iter().all(|event| match event {
            RecordedEvent::EmitKeystrokes(strokes) => strokes.iter().all(|stroke| !stroke.shift),
            _ => true,
        });
        assert!(
            all_strokes_unshifted,
            "every injected stroke must stay unshifted: {events:?}"
        );
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    /// Прогоняет таблицу именованных кейсов жестовых матриц: имя кейса
    /// попадает в сообщение паники, чтобы упавший сценарий был виден.
    fn run_named_cases(cases: &[(&str, fn())]) {
        for (name, case) in cases {
            if let Err(payload) = std::panic::catch_unwind(*case) {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string panic".to_string());
                panic!("case {name} failed: {message}");
            }
        }
    }

    /// Таблица жестов DoubleShift (T1.5/K15/X2): чистые границы стейт-машины
    /// и сценарии handle_event; каждый кейс — бывший отдельный тест.
    #[test]
    fn double_shift_gesture_matrix() {
        run_named_cases(&[
            (
                "check_double_shift_phase_mapping_and_default_boundaries",
                check_double_shift_phase_mapping_and_default_boundaries,
            ),
            (
                "check_double_shift_honours_configured_hold_cancel",
                check_double_shift_honours_configured_hold_cancel,
            ),
            (
                "double_shift_converts_last_word_within_configured_window",
                double_shift_converts_last_word_within_configured_window,
            ),
            (
                "x2_double_shift_twice_toggles_word_back_and_forth",
                x2_double_shift_twice_toggles_word_back_and_forth,
            ),
            (
                "toggle_back_respects_app_guard",
                toggle_back_respects_app_guard,
            ),
            (
                "double_shift_second_tap_outside_configured_window_is_ignored",
                double_shift_second_tap_outside_configured_window_is_ignored,
            ),
            (
                "double_shift_taps_faster_than_configured_min_gap_are_ignored",
                double_shift_taps_faster_than_configured_min_gap_are_ignored,
            ),
            (
                "double_shift_hold_longer_than_configured_limit_cancels_gesture",
                double_shift_hold_longer_than_configured_limit_cancels_gesture,
            ),
            (
                "double_shift_other_key_between_taps_cancels_gesture",
                double_shift_other_key_between_taps_cancels_gesture,
            ),
            (
                "double_shift_flag_off_disables_the_gesture",
                double_shift_flag_off_disables_the_gesture,
            ),
            (
                "double_shift_flag_off_skips_singleshift_tracking",
                double_shift_flag_off_skips_singleshift_tracking,
            ),
            (
                "doubleshift_fires_on_release_not_press",
                doubleshift_fires_on_release_not_press,
            ),
            (
                "doubleshift_lowercase_source_stays_lowercase",
                doubleshift_lowercase_source_stays_lowercase,
            ),
        ]);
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

    /// Второй тап DoubleShift через handle_event (T2): жест срабатывает на
    /// отпускании второго тапа, поэтому сценарий низводит и нажатие, и
    /// отпускание.
    fn second_shift_tap(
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
        .expect("second tap press must be handled");
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release must be handled");
    }

    /// Набирает 'ghbdtn' посимвольно.
    fn type_ghbdtn(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        type_key_sequence(
            app,
            controller,
            injector,
            state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_B,
                Key::KEY_D,
                Key::KEY_T,
                Key::KEY_N,
            ],
        );
        assert_eq!(state.token, "ghbdtn");
    }

    /// Число сработавших конвертаций (переключений раскладки) в журнале.
    fn count_layout_switches(events: &[RecordedEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .count()
    }

    fn single_shift_fires_after_window_expiry_when_enabled() {
        // одиночный тап срабатывает при включённом
        // флаге — на истечении окна (50 мс) слово 'ghbdtn' переносится в
        // противоположную раскладку (EN -> RU) механикой replace_last_token.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn single_shift_fires_before_next_event_after_window() {
        // Событие, пришедшее после истечения окна (буква следующего слова),
        // не отменяет распознанный жест: конвертация выполняется до его
        // обработки, буква начинает новый токен.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn single_shift_flag_off_disables_the_gesture() {
        // singleshift=false выключает жест — тап,
        // истечение окна и опрос не конвертируют ничего, токен сохраняется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.features.singleshift = false;
        config.features.singleshift_window_ms = 50;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn double_shift_still_converts_with_singleshift_enabled() {
        // двойной тап по-прежнему конвертирует, и
        // одиночный жест после него не срабатывает повторно (конфликт —
        // в пользу двойного).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(5000), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);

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

    /// Таблица жестов SingleShift (T3.3/Д4): истечение окна, событие после
    /// окна, выключенный флаг и приоритет двойного жеста.
    #[test]
    fn single_shift_gesture_matrix() {
        run_named_cases(&[
            (
                "single_shift_fires_after_window_expiry_when_enabled",
                single_shift_fires_after_window_expiry_when_enabled,
            ),
            (
                "single_shift_fires_before_next_event_after_window",
                single_shift_fires_before_next_event_after_window,
            ),
            (
                "single_shift_flag_off_disables_the_gesture",
                single_shift_flag_off_disables_the_gesture,
            ),
            (
                "double_shift_still_converts_with_singleshift_enabled",
                double_shift_still_converts_with_singleshift_enabled,
            ),
        ]);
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

    // Маршрутный счётчик для доказательства «selection-путь выполнен»:
    // поле reader'а — fn-указатель, поэтому счёт хранится в thread-local
    // ячейке. Каждый тест идёт в своём потоке; reader вызывается
    // синхронно из handle_event, поэтому параллельные тесты не видят
    // чужие инкременты (в отличие от общего static).
    thread_local! {
        static DIGITS_ROUTE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn digits_route_hits_reset() {
        DIGITS_ROUTE_HITS.with(|hits| hits.set(0));
    }

    fn digits_route_hits() -> usize {
        DIGITS_ROUTE_HITS.with(std::cell::Cell::get)
    }

    fn selection_reader_digits_counting() -> ClipboardResult<Option<String>> {
        DIGITS_ROUTE_HITS.with(|hits| hits.set(hits.get() + 1));
        selection_reader_digits()
    }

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
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "flag off: double shift must convert the last word"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    /// K12 (a)/X5: настоящий drag ЛКМ через handle_event — нажатие (граница
    /// слова), движение с зажатой кнопкой и отпускание (маркер завершения
    /// жеста выделения для эвристики свежести).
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
            PlatformInputEvent::MouseDragMotion {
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

    fn x5_selection_gesture_tracker_matrix() {
        // X5: чистый трекер жеста — маркер только от drag ЛКМ или двойного
        // клика ЛКМ; обычный клик и чужие кнопки маркера не дают.
        let base = Instant::now();
        let fresh = || SelectionGestureTracker {
            held: None,
            moved: false,
            last_click_end: None,
            last_matched_release: None,
        };

        // Drag ЛКМ → true.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        tracker.on_motion();
        assert!(tracker.on_release(MouseButton::Left, base + Duration::from_millis(10)));

        // Одиночный клик ЛКМ → false.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base));

        // Два клика ЛКМ с интервалом 100 мс → false, затем true (двойной клик).
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base));
        tracker.on_press(MouseButton::Left);
        assert!(tracker.on_release(MouseButton::Left, base + Duration::from_millis(100)));

        // Два клика ЛКМ с интервалом 2 с → оба false (окно 600 мс прошло).
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base));
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base + Duration::from_secs(2)));

        // Drag средней и правой кнопок → false.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Middle);
        tracker.on_motion();
        assert!(!tracker.on_release(MouseButton::Middle, base));
        tracker.on_press(MouseButton::Right);
        tracker.on_motion();
        assert!(!tracker.on_release(MouseButton::Right, base));

        // Motion ДО нажатия не считается: клик без движения → false.
        let mut tracker = fresh();
        tracker.on_motion();
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base));

        // Непарное отпускание ЛКМ (старт демона посреди drag'а) сразу после
        // клика — не второй клик пары: → false.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base));
        assert!(!tracker.on_release(MouseButton::Left, base + Duration::from_millis(100)));

        // Drag, затем простой клик в пределах окна — не двойной клик: конец
        // drag'а пару не открывает, обычный клик маркер не ставит.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Left);
        tracker.on_motion();
        assert!(tracker.on_release(MouseButton::Left, base));
        tracker.on_press(MouseButton::Left);
        assert!(!tracker.on_release(MouseButton::Left, base + Duration::from_millis(100)));

        // Третий клик пары продолжает серию (тройной клик выделяет абзац).
        let mut tracker = fresh();
        for offset in [0, 100, 200] {
            tracker.on_press(MouseButton::Left);
            let gesture = tracker.on_release(MouseButton::Left, base + Duration::from_millis(offset));
            assert_eq!(gesture, offset > 0, "click at {offset} ms");
        }

        // Движение при зажатой правой кнопке не делает её отпускание жестом
        // и не списывается непарным отпусканием левой.
        let mut tracker = fresh();
        tracker.on_press(MouseButton::Right);
        tracker.on_motion();
        assert!(!tracker.on_release(MouseButton::Left, base));
        assert!(!tracker.on_release(MouseButton::Right, base + Duration::from_millis(10)));
    }

    fn x5_plain_click_then_doubleshift_converts_word_not_selection() {
        // X5 (a): обычный клик (установка каретки) не ставит маркер —
        // DoubleShift конвертирует слово, stale selection не читается.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Plain click: press + release без motion.
        for event in [
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        ] {
            handle_event(app.clone(), &mut controller, &mut injector, &mut state, event)
                .expect("click must be handled");
        }
        assert!(
            state.mouse_drag_end.is_none(),
            "plain click must not set the selection marker"
        );

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            0,
            "selection reader must not be called after a plain click"
        );
        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
    }

    fn x5_drag_then_doubleshift_reads_selection() {
        // X5 (b): press + drag motion + release ставит маркер — DoubleShift
        // читает selection и идёт ConvertSelection-путём.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        mouse_drag(&app, &mut controller, &mut injector, &mut state);
        assert!(
            state.mouse_drag_end.is_some(),
            "a real drag must set the selection marker"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            1,
            "selection reader must be called after a drag"
        );
        assert!(
            log.snapshot().is_empty(),
            "selection path must not convert the typed word"
        );
    }

    fn x5_double_click_then_doubleshift_reads_selection() {
        // X5 (c): два клика ЛКМ подряд без motion — второй ставит маркер
        // (двойной клик выделяет слово), DoubleShift читает selection.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        for _ in 0..2 {
            for event in [
                PlatformInputEvent::MousePress {
                    button: MouseButton::Left,
                },
                PlatformInputEvent::MouseRelease {
                    button: MouseButton::Left,
                },
            ] {
                handle_event(app.clone(), &mut controller, &mut injector, &mut state, event)
                    .expect("click must be handled");
            }
        }
        assert!(
            state.mouse_drag_end.is_some(),
            "a double click must set the selection marker"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            1,
            "selection reader must be called after a double click"
        );
        assert!(
            log.snapshot().is_empty(),
            "selection path must not convert the typed word"
        );
    }

    #[test]
    fn selection_plain_click_clears_freshness_marker() {
        // M6/M27: обычный клик после настоящего drag'а инвалидирует маркер
        // свежести выделения; DoubleShift в пределах 5 с не читает primary
        // (счётчик-читатель не вызывается) и конвертирует последнее слово.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        mouse_drag(&app, &mut controller, &mut injector, &mut state);
        assert!(
            state.mouse_drag_end.is_some(),
            "setup: a completed drag must arm the selection marker"
        );

        // Обычный клик (press + release без motion) в пределах окна 5 с:
        // press обязан снять маркер прежнего drag'а.
        for event in [
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        ] {
            handle_event(app.clone(), &mut controller, &mut injector, &mut state, event)
                .expect("plain click must be handled");
        }
        assert!(
            state.mouse_drag_end.is_none(),
            "ordinary click must clear the previous selection freshness marker"
        );

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Изолируем именно отсутствие маркера: выживший drag в пределах
        // 5 с (без клавиатурной отметки) заставил бы DoubleShift прочитать
        // primary selection.
        state.last_keyboard_press = None;
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            0,
            "selection reader must not be called after a plain click cleared the marker"
        );
        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
    }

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
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Свежий drag-end «только что» без клавиатурной активности после.
        state.note_mouse_drag_end(Instant::now());
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "empty selection must fall back to the last-word conversion"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        // Пустой selection не дошёл до ConvertSelection-пути.
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    fn doubleshift_selection_path_spends_freshness_marker() {
        // D14: selection-путь жеста тратит маркер свежести primary —
        // state.mouse_drag_end сброшен, и следующий жест в том же окне не
        // примет устаревший primary за «свежий».
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = selection_reader_digits;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        state.note_mouse_drag_end(Instant::now());
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        assert!(
            state.mouse_drag_end.is_none(),
            "D14: freshness marker must be spent by the selection-path gesture"
        );
    }

    fn doubleshift_flag_on_selection_read_failure_falls_back_to_last_word() {
        // K10: флаг on + ошибка чтения selection (на хосте без xclip/xsel/
        // wl-paste) — жест не теряется: конвертация последнего слова.
        // K12 (a): выделение активно (свежий drag-end моделируется напрямую).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || Err(ClipboardError::NotAvailable);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        state.note_mouse_drag_end(Instant::now());
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "failed selection read must fall back to the last-word conversion"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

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
        // M3: proof of the selection route — the reader itself (only the
        // selection path calls it; the field is an fn pointer, so the count
        // lives in a static). Identity conversion ("1234" looks the same in
        // both layouts) no longer counts selected_text_conversions — nothing
        // was applied on screen.
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        assert!(
            log.snapshot().is_empty(),
            "selection path must not convert the typed word (no switch_to, no injection)"
        );
        assert!(
            state.token.is_empty(),
            "the gesture consumed the token situation: buffer cleared"
        );
        assert_eq!(
            digits_route_hits(),
            1,
            "non-empty selection must go through the ConvertSelection path (reader invoked)"
        );
        assert_eq!(
            app.lock().stats.selected_text_conversions,
            0,
            "identity conversion must not count as an applied conversion (M3)"
        );
    }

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
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "keyboard activity after the drag must route the gesture to the word path"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    fn doubleshift_stale_drag_converts_last_word() {
        // K12 (a): drag-end старше окна свежести — выделение неактивно
        // даже без клавиатурной активности после него: вечное primary не
        // перехватывает жест (canary-читатель паникует при чтении).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("selection older than the freshness window must not be read")
        };
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Drag на секунду позже окна свежести; клавиатурной активности после
        // него нет (изолируем именно окно свежести).
        state.note_mouse_drag_end(
            Instant::now() - (SELECTION_FRESHNESS_WINDOW + Duration::from_secs(1)),
        );
        state.last_keyboard_press = None;

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru)),
            "a stale drag must route the gesture to the word path"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        // X2: токен — инжектированная замена в целевой раскладке.
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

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
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn single_shift_next_keypress_within_window_cancels() {
        // Другая клавиша между тапом и истечением окна (набор следующего
        // слова, заглавной буквы) отменяет жест: конвертировать «последнее
        // слово» после изменения токена нельзя.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn single_shift_skips_layout_switch_when_word_is_identical_in_target() {
        // Слово, выглядящее в целевой раскладке так же (цифры), не
        // конвертируется: смену раскладки системы жест не выполняет.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(single_shift_config(50), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    /// Таблица selection-пути DoubleShift (K10/K12/X5): чистые предикаты,
    /// маршрутизация слово/выделение и конфликт с SingleShift.
    #[test]
    fn selection_gesture_matrix() {
        run_named_cases(&[
            (
                "doubleshift_selection_path_choice_is_pure_function_of_len_and_flag",
                doubleshift_selection_path_choice_is_pure_function_of_len_and_flag,
            ),
            (
                "doubleshift_flag_off_converts_last_word_without_reading_selection",
                doubleshift_flag_off_converts_last_word_without_reading_selection,
            ),
            (
                "x5_selection_gesture_tracker_matrix",
                x5_selection_gesture_tracker_matrix,
            ),
            (
                "x5_plain_click_then_doubleshift_converts_word_not_selection",
                x5_plain_click_then_doubleshift_converts_word_not_selection,
            ),
            (
                "x5_drag_then_doubleshift_reads_selection",
                x5_drag_then_doubleshift_reads_selection,
            ),
            (
                "x5_double_click_then_doubleshift_reads_selection",
                x5_double_click_then_doubleshift_reads_selection,
            ),
            (
                "selection_input_active_pure_matrix",
                selection_input_active_pure_matrix,
            ),
            (
                "is_modifier_key_covers_modifier_pairs",
                is_modifier_key_covers_modifier_pairs,
            ),
            (
                "doubleshift_flag_on_empty_selection_converts_last_word",
                doubleshift_flag_on_empty_selection_converts_last_word,
            ),
            (
                "doubleshift_selection_path_spends_freshness_marker",
                doubleshift_selection_path_spends_freshness_marker,
            ),
            (
                "keyboard_shift_arrow_selection_then_doubleshift_reads_selection",
                keyboard_shift_arrow_selection_then_doubleshift_reads_selection,
            ),
            (
                "keyboard_shift_selection_keys_matrix",
                keyboard_shift_selection_keys_matrix,
            ),
            (
                "keyboard_shift_selection_plain_arrow_invalidates_marker",
                keyboard_shift_selection_plain_arrow_invalidates_marker,
            ),
            (
                "plain_typing_after_keyboard_selection_invalidates",
                plain_typing_after_keyboard_selection_invalidates,
            ),
            (
                "ctrl_a_selection_then_doubleshift_reads_selection",
                ctrl_a_selection_then_doubleshift_reads_selection,
            ),
            (
                "doubleshift_flag_on_selection_read_failure_falls_back_to_last_word",
                doubleshift_flag_on_selection_read_failure_falls_back_to_last_word,
            ),
            (
                "doubleshift_flag_on_nonempty_selection_takes_selection_path",
                doubleshift_flag_on_nonempty_selection_takes_selection_path,
            ),
            (
                "doubleshift_keyboard_press_after_drag_converts_last_word",
                doubleshift_keyboard_press_after_drag_converts_last_word,
            ),
            (
                "doubleshift_stale_drag_converts_last_word",
                doubleshift_stale_drag_converts_last_word,
            ),
            (
                "single_shift_second_tap_in_window_resolves_in_favor_of_double",
                single_shift_second_tap_in_window_resolves_in_favor_of_double,
            ),
            (
                "single_shift_next_keypress_within_window_cancels",
                single_shift_next_keypress_within_window_cancels,
            ),
            (
                "single_shift_skips_layout_switch_when_word_is_identical_in_target",
                single_shift_skips_layout_switch_when_word_is_identical_in_target,
            ),
        ]);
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
        let mut state = RuntimeState::with_focus_tracking(
            Layout::EnUs,
            flag,
            Arc::new(AtomicU64::new(0)),
            Arc::new(HeldKeys::new()),
        );
        state.token = "pr".to_string();
        state.token_window = Some(ActiveWindowContext {
            app_name: Some("old-app".to_string()),
            window_class: Some("OldApp".to_string()),
            field_kind: FieldKind::Normal,
            title: None,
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
    fn focus_change_clears_selection_freshness_marker() {
        // M6/M27: смена активного окна снимает маркер свежести выделения —
        // primary прежнего окна не должен подхватываться DoubleShift в новом.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());

        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag);
        state.note_mouse_drag_end(Instant::now());
        assert!(
            state.mouse_drag_end.is_some(),
            "setup: marker must be armed before focus change"
        );
        let mut controller = RecordingLayoutController::new(EventLog::default());

        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert!(
            state.mouse_drag_end.is_none(),
            "focus change must clear the selection freshness marker"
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
            Arc::new(HeldKeys::new()),
        );
        let mut injector = RecordingInjector::new(EventLog::default());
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
            title: None,
        }
    }

    #[test]
    fn app_profile_overrides_injection_and_layout_switch_delays() {
        // профиль меняет тайминги для матчящегося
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
        // без матча — глобальные engine.timings.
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
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    /// Набирает 'ghbdtn' и завершает пробелом при заданном числе
    /// непрочитанных press-событий за границей: симулируется сдвигом
    /// processed_presses относительно счётчика ридеров (ридер посчитал
    /// press'ы, бэкенд-цикл их ещё не потребил — как при наборе в очереди).
    fn type_ghbdtn_and_space_with_pending(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        unread_presses: usize,
    ) -> bool {
        type_ghbdtn(app, controller, injector, state);
        // Симуляция «ридер насчитал N press'ов, батч ещё в очереди»:
        // сдвигаем счётчик ридеров, processed_presses НЕ трогаем — press'ы
        // бэкендом ещё не потреблены (unit-среда не гоняет реальных ридеров,
        // обратная арифметика через saturating_sub съелась бы нулём).
        if unread_presses > 0 {
            state
                .physical_press_counter
                .fetch_add(unread_presses as u64, Ordering::Release);
        }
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

    fn pending_input_events_postpone_boundary_replacement() {
        // за событием-границей стоят непрочитанные
        // события ввода (быстрый набор) — инъекция не выполняется на этом
        // событии: ввод не трогается, граница переадресуется приложению,
        // замена откладывается до тишины.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn deferred_replacement_runs_at_next_silence() {
        // K1 (a): на тишине отложенная с границы замена исполняется с теми же
        // инъекционными механиками и side-эффектами, что и незамедленная.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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

    fn deferred_replacement_carries_peel_fields_faithfully() {
        // peel-решение проходит через
        // отложенную ветку с полными полями: original_token — весь токен
        // (область стирания), word — префикс, replacement — префикс с
        // приклеенной пунктуацией. Подмена полей в deferred-ветке иначе
        // не была бы замечена тестами.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_key_sequence(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &[
                Key::KEY_G,
                Key::KEY_H,
                Key::KEY_B,
                Key::KEY_D,
                Key::KEY_T,
                Key::KEY_N,
                Key::KEY_COMMA,
            ],
        );
        assert_eq!(state.token, "ghbdtn,");
        // Непрочитанные press'ы за границей — замена откладывается.
        state
            .physical_press_counter
            .fetch_add(3, Ordering::Release);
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
        assert!(should_forward, "boundary keystroke must be forwarded");
        assert!(state.token.is_empty());

        {
            let pending = state
                .pending_replacement
                .as_ref()
                .expect("replacement must be deferred to the next silence");
            assert_eq!(pending.original_token, "ghbdtn,");
            assert_eq!(pending.word, "ghbdtn");
            assert_eq!(pending.replacement, "привет,");
            assert_eq!(pending.boundary, ' ');
            assert_eq!(pending.target_layout, Layout::Ru);
        }

        // Тишина: исполнение — 8 backspace (весь токен с пунктуацией +
        // граница-пробел), перенабор «привет » (замена + граница).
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
            Some(&RecordedEvent::SwitchTo(Layout::Ru))
        );
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 8);
        assert_eq!(
            emitted_chars(&events),
            "привет, ".chars().collect::<Vec<char>>()
        );
        assert!(state.pending_replacement.is_none());
    }

    fn deferred_replacement_cancelled_by_continued_typing() {
        // K1 (a): набор продолжился после границы — курсор сместился,
        // отложенная замена отменяется (иначе backspaces стёрли бы новый текст).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
    fn second_shift_press_cancels_pending_replacement() {
        // тап Shift жеста DoubleShift — курсор-двигающее нажатие:
        // отложенная замена снимается ДО диспетчеризации жеста (иначе
        // force-relayout слова столкнулся бы с отложенной заменой).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(
            state.pending_replacement.is_some(),
            "precondition: deferred replacement must exist"
        );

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
        assert!(
            state.pending_replacement.is_none(),
            "shift press must cancel the deferred replacement"
        );
    }

    /// PasteClipboard-обёртка: имитирует ввод пользователя во время
    /// подготовки замены — stage увеличивает счётчик физических нажатий,
    /// детерминируя гонку между замером решения и Ctrl+V.
    struct RacingPasteClipboard {
        inner: FakePasteClipboard,
        counter: Arc<AtomicU64>,
    }

    impl crate::selected_text::PasteClipboard for RacingPasteClipboard {
        fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
            self.counter.fetch_add(1, Ordering::AcqRel);
            self.inner.stage(replacement)
        }

        fn restore(&self, saved: Option<String>, our_replacement: &str) {
            self.inner.restore(saved, our_replacement);
        }
    }

    #[test]
    fn selection_raced_never_restores_freshness() {
        // гонка (ввод пользователя после замера решения)
        // отменяет paste-путь замены выделения; потраченный D14-маркер
        // свежести при этом НЕ возвращается — следующий жест не примет
        // устаревший primary за свежий.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let counter = Arc::new(AtomicU64::new(0));
        let mut state = RuntimeState::with_focus_tracking(
            Layout::EnUs,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            counter.clone(),
            Arc::new(HeldKeys::new()),
        );
        state.doubleshift_selection_reader = || Ok(Some("ghbdtn".to_string()));
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let clipboard = RacingPasteClipboard {
            inner: FakePasteClipboard::available(log.clone(), "старый текст"),
            counter,
        };

        // «Протраченный» маркер: гонка не должна вернуть свежий drag-end.
        let stale_marker = Instant::now() - Duration::from_secs(3600);
        state.mouse_drag_end = Some(stale_marker);

        let result = super::convert_prepared_selection(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            "ghbdtn",
            crate::selected_text::SelectionConversionStrategy::Engine,
            &crate::selected_text::NoopPrimarySelectionStore,
            true,
            &clipboard,
        );
        // Исход Raced поглощается (record_raced + warn, Ok):
        // проверяем семантику, а не тип ошибки — Ctrl+V не было.
        let _ = result;
        assert_eq!(
            state.mouse_drag_end,
            Some(stale_marker),
            "raced outcome must not restore a fresh selection marker"
        );
        let events = log.snapshot();
        assert!(
            !events.iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_V.code()
            )),
            "raced selection must not inject Ctrl+V: {events:?}"
        );
    }

    fn suppressed_injection_performs_no_side_effects() {
        // safe_inject_text вернул Ok(false) — замена
        // не выполнена: ни звука, ни remember_auto_correction, ни обновления
        // active_layout; ничего не инжектируется.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.sounds.enabled = true;
        let app = replace_daemon_app(config, temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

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
        // Честный исход: подавленная инъекция не двигает ни active_layout,
        // ни статистику (решение уже принято выше — process_token ничего
        // не записывает; Suppressed-ветка тоже ничего не пишет).
        assert_eq!(
            guard.active_layout,
            Layout::EnUs,
            "suppressed replacement must not move active_layout"
        );
        assert_eq!(
            guard.stats.corrected_words, 0,
            "suppressed replacement must not count as a corrected word"
        );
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

    fn idle_timeout_alone_does_not_touch_last_error_or_recovery() {
        // «нездоровье» по одному idle-таймауту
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
        let mut injector = RecordingInjector::new(EventLog::default());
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
        let mut injector = RecordingInjector::new(EventLog::default());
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

    #[test]
    fn backend_loop_ticks_global_heartbeat_while_idle() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let (_keep_sender, receiver) = std::sync::mpsc::channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let health = BackendHealth::new(5, 60000);
        let mut state = RuntimeState::new(Layout::EnUs);
        let mut injector = RecordingInjector::new(EventLog::default());
        let mut controller = RecordingLayoutController::new(EventLog::default());
        let heartbeat = watchdog::global_heartbeat();
        let before = heartbeat.load(Ordering::Relaxed);
        run_backend_loop(
            app,
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            true,
        )
        .expect("loop must exit cleanly on stop");
        let after = heartbeat.load(Ordering::Relaxed);
        assert!(
            after.wrapping_sub(before) >= 2,
            "idle evdev backend loop must keep the global heartbeat alive: {before} -> {after}"
        );
    }

    #[test]
    fn grab_watchdog_passive_override_stops_forwarding() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let registry = GrabRegistry::new();
        registry.request_passive();

        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyPress {
                key: Key::KEY_X,
            }]))
            .expect("seed key press batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app,
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            Some(&registry),
            false,
        )
        .expect("loop must exit cleanly on stop");

        assert!(
            state.passive_capture,
            "watchdog passive request must update runtime state"
        );
        assert_eq!(state.token, "x", "passive monitoring still accumulates token");
        assert!(
            !log.snapshot().iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_X.code()
            )),
            "grab watchdog passive override must stop forwarding: {:?}",
            log.snapshot()
        );
        drop(sender);
    }

    // ---- K6: гонки пробела в конце предложения — счётчик press'ов и батч ----

    // K6 (c)/K11: батч-инжектор и race-контроллер — режимы единых моков
    // RecordingInjector::batched и RecordingLayoutController::race.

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

    fn replace_last_token_defers_when_presses_arrived_after_decision() {
        // K6 (b), проверка 1: ридер успел забрать новые press'ы после замера
        // решения — инъекция не выполняется вовсе (ни backspace, ни символы,
        // ни даже переключение раскладки), ошибка ReplacementRaced.
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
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
            physical_held_keys: None,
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

    fn replace_last_token_defers_when_presses_arrive_during_layout_verify() {
        // K6 (b), проверка 2: press пришёл в verify-окне (verify-петля +
        // пауза активации раскладки открывают второе окно в десятки мс) —
        // backspace-фаза ещё не началась, инъекция отменяется целиком.
        // Задокументированная цена: раскладка уже переключена (свитч без
        // порчи текста; повторится на ближайшей тишине).
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let counter = Arc::new(AtomicU64::new(0));
        let mut controller =
            RecordingLayoutController::race(log.clone(), counter.clone(), Layout::EnUs);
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
            physical_held_keys: None,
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

    fn replace_last_token_proceeds_on_race_for_manual_policy() {
        // K12 (b), проверка 1 при manual-политике: press'ы, пришедшие в окне
        // между решением и инъекцией, НЕ откладывают manual-замену
        // (DoubleShift/hotkey — пользователь запросил жест явно, батч-инъекция
        // делает окно гонки микро-) — замена выполняется немедленно, дельта
        // только логируется в debug.
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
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
            physical_held_keys: None,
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

    fn replace_last_token_proceeds_on_race_during_layout_verify_for_manual_policy() {
        // K12 (b), проверка 2 при manual-политике: press в verify-окне тоже
        // не отменяет manual-замену — backspace-фаза выполняется.
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
        let counter = Arc::new(AtomicU64::new(0));
        let mut controller =
            RecordingLayoutController::race(log.clone(), counter.clone(), Layout::EnUs);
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
            physical_held_keys: None,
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

    fn replace_last_token_erases_whole_phase_in_one_batch() {
        // K6 (c): фаза стирания — ровно ОДИН вызов emit_key_clicks со всеми
        // backspace'ами (токен + граница, общий префикс пуст → 7 кликов),
        // без посимвольных кликов; пачка после переключения раскладки и до
        // перенабора.
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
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
            physical_held_keys: None,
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

    fn replace_last_token_retypes_in_one_batch_with_exact_keystrokes() {
        // K11: перенабор — ровно ОДИН вызов emit_keystrokes со всеми
        // кейстroke'ами хвоста (включая границу), порядок = порядок символов
        // замены, shift-флаги вычислены по целевой раскладке и caps-факту:
        // «Пр » → [Shift+KEY_G ('П'), KEY_H ('р'), KEY_SPACE].
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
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
            physical_held_keys: None,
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

    fn deferred_replacement_postponed_when_presses_race_the_window() {
        // K6 (b): в окне между проверкой тишины и инъекцией отложенной
        // замены ридер забрал новые press'ы (имитация опросом раскладки в
        // RecordingLayoutController::race) — замена возвращается в ожидание, ничего
        // не инжектируется, side-эффектов нет. Штатное исполнение без гонки
        // покрывает deferred_replacement_runs_at_next_silence.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        let initial_log_len = log.snapshot().len();

        // Исполнение на тишине, но опрос раскладки в verify-петле двигает
        // счётчик press'ов — вторая проверка откладывает замену.
        let counter = state.physical_press_counter.clone();
        let mut race_controller =
            RecordingLayoutController::race(log.clone(), counter, Layout::EnUs);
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
        // Гонка не двигает active_layout и статистику: Deferred ещё не
        // разрешился в Applied (ср. suppressed_injection_performs_no_side_effects).
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(app.lock().stats.corrected_words, 0);
        assert!(
            state.take_recent_false_positive().is_none(),
            "raced replacement must not remember_auto_correction"
        );
    }

    fn deferred_replacement_gives_up_failed_after_two_postponements() {
        // Bounded retries: suppressed/raced re-queue increments retries;
        // the 2nd postponement is terminal Failed (record_failed + last_error),
        // the replacement is NOT re-queued a third time.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());

        let counter = state.physical_press_counter.clone();
        let mut race_controller =
            RecordingLayoutController::race(log.clone(), counter, Layout::EnUs);

        for attempt in 1..=2u32 {
            execute_deferred_replacement(
                &app,
                &mut race_controller,
                &mut injector,
                &mut state,
                &Arc::new(AtomicUsize::new(0)),
            )
            .expect("raced postponement must be swallowed");
            if attempt < 2 {
                assert!(
                    state.pending_replacement.is_some(),
                    "postponement {attempt} must re-queue"
                );
                assert_eq!(app.lock().stats.failed_replacements, 0);
            }
        }

        assert!(
            state.pending_replacement.is_none(),
            "2nd postponement must give up, not re-queue"
        );
        {
            let guard = app.lock();
            assert_eq!(
                guard.stats.failed_replacements, 1,
                "giving up must record exactly one Failed outcome"
            );
            assert_eq!(
                guard.last_error.as_deref(),
                Some("deferred replacement postponed 2 times; giving up until the word is retyped")
            );
            assert_eq!(guard.stats.corrected_words, 0);
        }
        assert_eq!(app.lock().active_layout, Layout::EnUs);
    }

    fn deferred_execution_blocked_by_pending_batch_even_when_delta_zero() {
        // M4 (барьер гонки отложенного исполнения): ридер резервировал батч и
        // посчитал press ДО того, как бэкенд снял базовую линию (новый порядок
        // ридера: pending-резерв раньше подсчёта). Дельта от базовой линии —
        // ноль, press «спрятан» в ней; единственная защита на этом интервале —
        // проверка pending_batches. Исполнение обязано отложиться, инъекции
        // быть не должно (старый порядок «счётчик → резерв» проходил обе
        // проверки впустую).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        let initial_log_len = log.snapshot().len();

        // Ридер: reserve_batch() уже сдвинул pending, count_presses() —
        // счётчик; бэкенд батч не потреблял (processed_presses не менялся).
        let counter = state.physical_press_counter.clone();
        counter.fetch_add(1, Ordering::Release);
        let pending_batches = Arc::new(AtomicUsize::new(1));

        let mut quiet_controller = RecordingLayoutController::new(log.clone());
        execute_deferred_replacement(
            &app,
            &mut quiet_controller,
            &mut injector,
            &mut state,
            &pending_batches,
        )
        .expect("pending batch must postpone execution, not fail");

        assert!(
            state.pending_replacement.is_some(),
            "pending batch must keep the replacement pending for the next silence tick"
        );
        let events = &log.snapshot()[initial_log_len..];
        assert_eq!(
            count_backspace_clicks(events),
            0,
            "no backspace may be injected while a batch is pending"
        );
        assert!(
            emitted_chars(events).is_empty(),
            "no character may be injected while a batch is pending"
        );
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(app.lock().stats.corrected_words, 0);
    }

    fn boundary_defers_on_press_counted_during_layout_poll() {
        // M4 (граничный вариант): press засчитан ридером во время
        // Force-опроса раскладки на границе — после замера базовой линии
        // (interactive.rs:1490), но до гейта откладки. Живая оценка
        // unread_presses видит его; снапшот перед событием (старое
        // поведение) — нет, и инъекция перемешалась бы с набором.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Ридеры больше ничего не насчитали: processed = счётчику.
        state.processed_presses = state.physical_press_counter.load(Ordering::Acquire);

        // Границу обрабатывает контроллер, чей current_layout двигает счётчик
        // press'ов — как ридер, считающий press'ы, приходящие во время
        // Force-опроса раскладки на границе.
        let counter = state.physical_press_counter.clone();
        let mut race_controller =
            RecordingLayoutController::race(log.clone(), counter, Layout::EnUs);

        handle_event(
            app.clone(),
            &mut race_controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("space press must be handled");

        assert!(
            state.pending_replacement.is_some(),
            "press counted during the boundary layout poll must defer the replacement"
        );
        assert!(
            emitted_chars(&log.snapshot()).is_empty(),
            "no character may be injected when the boundary defers"
        );
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(app.lock().stats.corrected_words, 0);
    }

    fn deferred_replacement_cancelled_by_typing_counts_nothing() {
        // Deferred → Cancelled: терминальный переход по новому вводу не
        // двигает ни corrected_words, ни active_layout, и повторное
        // исполнение (pending уже снят) ничего не досчитывает.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        assert_eq!(
            app.lock().stats.corrected_words,
            0,
            "Deferred must not count before it resolves"
        );
        assert_eq!(app.lock().active_layout, Layout::EnUs);

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("'x' press must be handled");
        assert!(state.pending_replacement.is_none());

        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("executor without a pending replacement must be a no-op");
        assert_eq!(app.lock().stats.corrected_words, 0);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert!(log.snapshot().is_empty());
    }

    fn deferred_replacement_applied_counts_exactly_once() {
        // Deferred → Applied: ровно один corrected_words и active_layout;
        // второй тик тишины (pending снят) счёт не дублирует.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        assert_eq!(app.lock().stats.corrected_words, 0);

        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("deferred replacement must apply at silence");
        assert!(state.pending_replacement.is_none());
        assert_eq!(app.lock().stats.corrected_words, 1);
        assert_eq!(app.lock().active_layout, Layout::Ru);

        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &Arc::new(AtomicUsize::new(0)),
        )
        .expect("second tick must be a no-op");
        assert_eq!(
            app.lock().stats.corrected_words,
            1,
            "Applied must be recorded exactly once"
        );
    }

    // --- L2: CompletedWord на пустом буфере токена -------------------------

    /// L2: нажатие клавиши через handle_event с возвратом should_forward.
    fn press_key(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        key: Key,
    ) -> bool {
        handle_event(
            app.clone(),
            controller,
            injector,
            state,
            PlatformInputEvent::KeyPress { key },
        )
        .expect("key press must be handled")
    }

    /// L2: символы батча keystrokes в заданной раскладке.
    fn emitted_chars_in_layout(events: &[RecordedEvent], layout: Layout) -> Vec<char> {
        events
            .iter()
            .flat_map(|event| match event {
                RecordedEvent::EmitKeystrokes(strokes) => strokes
                    .iter()
                    .filter_map(|stroke| key_to_char(layout.clone(), stroke.key, stroke.shift, false))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// L2: набор «pr» + пробел — граница Keep (ниже min_auto_len) остаётся
    /// на экране оригиналом и пишет запись CompletedWord.
    fn type_pr_space_keep(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
    ) {
        for key in [Key::KEY_P, Key::KEY_R, Key::KEY_SPACE] {
            assert!(press_key(app, controller, injector, state, key));
        }
        assert!(state.token.is_empty());
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "pr".to_string(),
                token_layout: Layout::EnUs,
                boundary: Some(' '),
            })
        );
    }

    #[test]
    fn completed_word_keep_boundary_relayouts_kept_word() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_pr_space_keep(&app, &mut controller, &mut injector, &mut state);
        assert!(log.snapshot().is_empty(), "Keep must not inject anything");

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let expected_word = myswitcher_core::keyboard::remap_token("pr", Layout::Ru);
        let mut expected_chars: Vec<char> = expected_word.chars().collect();
        expected_chars.push(' ');

        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 3);
        assert_eq!(emitted_chars(&events), expected_chars);
        assert!(state.token.is_empty());
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: expected_word,
                token_layout: Layout::Ru,
                boundary: Some(' '),
            })
        );
    }

    #[test]
    fn grab_mode_auto_boundary_replacement_omits_unforwarded_boundary() {
        // Grab mode: handle_event runs BEFORE the loop forwards the physical
        // boundary key, so the app has not received the trailing space yet.
        // The replacement must erase only the word and retype it without the
        // boundary; the physical Space is forwarded afterwards. Including the
        // boundary would do one extra backspace (eating a letter: нашел→наёл)
        // and duplicate the space.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        let before = log.snapshot().len();
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("space boundary must be handled");
        assert!(should_forward, "physical Space must still be forwarded in grab mode");

        let events: Vec<_> = log.snapshot().into_iter().skip(before).collect();
        assert_eq!(
            count_backspace_clicks(erasure_phase(&events)),
            6,
            "only the 6 word chars are on screen before the boundary key is forwarded: {events:?}"
        );
        assert_eq!(
            emitted_chars_in_layout(&events, Layout::Ru),
            "привет".chars().collect::<Vec<_>>(),
            "replacement must not retype the unforwarded boundary space: {events:?}"
        );
    }

    /// grab-режим, граница «:» (Shift+;), набранная в EN.
    /// Applied-замена переключает раскладку на RU, после чего loop переадресует
    /// «сырую» KEY_SEMICOLON — под RU это «ж», а не знак, набранный
    /// пользователем. Демон обязан напечатать «:» синтетически под целевой
    /// раскладкой, не переадресовать физический press и пометить его release
    /// глотаемым. Клавиша с одинаковым выводом в обеих раскладках (пробел)
    /// по-прежнему переадресуется как есть.
    #[test]
    fn grab_mode_colon_boundary_emits_intended_punctuation_and_suppresses_raw_key() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Физический Shift удерживается: «:» набирается как Shift+;.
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
        let before = log.snapshot().len();
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SEMICOLON,
            },
        )
        .expect("colon boundary must be handled");
        assert!(
            !should_forward,
            "raw KEY_SEMICOLON must not be forwarded after the layout switch (it would type 'ж' under RU)"
        );

        let events: Vec<_> = log.snapshot().into_iter().skip(before).collect();
        // Итог на экране в grab-режиме: замена + напечатанный синтетически
        // знак границы (сам знак в область стирания/перенабора не входил).
        assert_eq!(
            emitted_chars_in_layout(&events, Layout::Ru),
            "привет:".chars().collect::<Vec<_>>(),
            "replacement must retype the word and then type the boundary ':' synthetically: {events:?}"
        );
        let expected_boundary_stroke =
            myswitcher_platform::char_to_keystroke(Layout::Ru, ':', false)
                .expect("RU keymap must emit ':'");
        let retype_batch_index = events
            .iter()
            .position(|event| {
                matches!(event, RecordedEvent::EmitKeystrokes(keys) if keys.len() == 6)
            })
            .expect("retype must be one emit_keystrokes batch");
        let boundary_batch_index = events
            .iter()
            .position(|event| {
                matches!(event, RecordedEvent::EmitKeystrokes(keys)
                    if keys.as_slice() == [expected_boundary_stroke])
            })
            .expect("the boundary ':' must be typed synthetically under the target layout: {events:?}");
        assert!(
            boundary_batch_index > retype_batch_index,
            "the boundary keystroke must follow the replacement retype: {events:?}"
        );
        // Review: Shift, физически удерживаемый для «:», отпускается до
        // синтетического перенабора/границы и восстанавливается после них,
        // чтобы синтетические Shift press/release не конфликтовали с
        // физическим удержанием и закрывали строку в согласованном состоянии.
        let shift_code = Key::KEY_LEFTSHIFT.code();
        let shift_release_index = events
            .iter()
            .position(
                |event| matches!(event, RecordedEvent::EmitKeyRelease(code) if *code == shift_code),
            )
            .expect("physically held Shift must be released before synthetic retype");
        let shift_restore_index = events
            .iter()
            .rposition(
                |event| matches!(event, RecordedEvent::EmitKeyPress(code) if *code == shift_code),
            )
            .expect("physically held Shift must be restored after the boundary stroke");
        assert!(
            shift_release_index < retype_batch_index,
            "Shift release must precede the retype batch: {events:?}"
        );
        assert!(
            shift_restore_index > boundary_batch_index,
            "held Shift must be restored after the synthetic boundary stroke: {events:?}"
        );

        // Release физической клавиши границы помечен глотаемым: он не
        // переадресуется приложению без парного press'а.
        let should_forward_release = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_SEMICOLON,
            },
        )
        .expect("colon release must be handled");
        assert!(
            !should_forward_release,
            "the suppressed boundary release must not be forwarded"
        );
    }

    /// held-key-aware injector must not see duplicate
    /// presses or lose the physically held Shift when a shifted boundary (':')
    /// is emitted synthetically after the word replacement.
    #[test]
    fn grab_mode_colon_boundary_preserves_held_shift_without_duplicate_press() {
        #[derive(Default)]
        struct HeldShiftInjector {
            held: std::collections::HashSet<u16>,
            dropped_duplicate_presses: usize,
        }

        impl Injector for HeldShiftInjector {
            fn emit_key_press(&mut self, key: Key) -> Result<()> {
                if !self.held.insert(key.code()) {
                    self.dropped_duplicate_presses += 1;
                }
                Ok(())
            }

            fn emit_key_release(&mut self, key: Key) -> Result<()> {
                self.held.remove(&key.code());
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "held-shift-boundary"
            }
        }

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let mut controller = RecordingLayoutController::new(EventLog::default());
        let mut injector = HeldShiftInjector::default();
        let shift_code = Key::KEY_LEFTSHIFT.code();

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            let should_forward = handle_event(
                app.clone(),
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("letter press must be handled");
            assert!(should_forward, "letter press must be forwarded in grab mode");
            super::forward_event(&mut injector, PlatformInputEvent::KeyPress { key })
                .expect("forward letter press");
            super::forward_event(
                &mut injector,
                PlatformInputEvent::KeyRelease { key },
            )
            .expect("forward letter release");
        }
        assert_eq!(state.token, "ghbdtn");

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled");
        assert!(should_forward);
        super::forward_event(
            &mut injector,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("forward held shift press");
        assert!(injector.held.contains(&shift_code));

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SEMICOLON,
            },
        )
        .expect("colon boundary must be handled");
        assert!(
            !should_forward,
            "raw semicolon must not be forwarded after the layout switch"
        );
        assert_eq!(
            injector.dropped_duplicate_presses, 0,
            "held Shift must be released before synthetic shift strokes"
        );
        assert!(
            injector.held.contains(&shift_code),
            "physically held Shift must be restored after the synthetic boundary stroke"
        );
        assert!(state.token.is_empty());
        assert_eq!(
            state.completed_word.as_ref().map(|word| word.on_screen.as_str()),
            Some("привет")
        );

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("physical shift release must be handled");
        assert!(should_forward);
        super::forward_event(
            &mut injector,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("forward physical shift release");
        assert!(!injector.held.contains(&shift_code));
    }

    /// an error while emitting only the synthetic
    /// boundary stroke must not early-return past token cleanup/Applied commit.
    #[test]
    fn grab_boundary_emit_failure_keeps_applied_word_state() {
        struct FailBoundaryInjector;

        impl Injector for FailBoundaryInjector {
            fn emit_key_press(&mut self, _key: Key) -> Result<()> {
                Ok(())
            }

            fn emit_key_release(&mut self, _key: Key) -> Result<()> {
                Ok(())
            }

            fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
                if keys.len() == 1 {
                    anyhow::bail!("boundary stroke emission failed");
                }
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "fail-boundary"
            }
        }

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let mut controller = RecordingLayoutController::new(EventLog::default());
        let mut injector = FailBoundaryInjector;

        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            assert!(
                handle_event(
                    app.clone(),
                    &mut controller,
                    &mut injector,
                    &mut state,
                    PlatformInputEvent::KeyPress { key },
                )
                .expect("letter press must be handled")
            );
        }
        let _ = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled");

        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SEMICOLON,
            },
        )
        .expect("boundary emission error must not propagate as event failure");
        assert!(
            !should_forward,
            "physical boundary press stays suppressed even if its synthetic emission fails"
        );
        assert!(state.token.is_empty(), "token buffer must be restored/cleared");
        assert_eq!(
            state.completed_word.as_ref().map(|word| word.on_screen.as_str()),
            Some("привет"),
            "word replacement must stay recorded as applied"
        );
        assert_eq!(
            app.lock().active_layout,
            Layout::Ru,
            "layout switch from the applied word replacement must be committed"
        );
        assert!(state.consumed_release_keys.contains(&Key::KEY_SEMICOLON));
    }

    #[test]
    fn completed_word_applied_boundary_toggles_back() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert!(press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_SPACE
        ));
        assert!(state.token.is_empty());
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "привет".to_string(),
                token_layout: Layout::Ru,
                boundary: Some(' '),
            })
        );
        let boundary_len = log.snapshot().len();
        assert!(boundary_len > 0, "Applied boundary must inject replacement");
        // Suppress-окно инъекции границы истекает до жеста.
        thread::sleep(Duration::from_millis(200));

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let first_events: Vec<_> = log.snapshot().into_iter().skip(boundary_len).collect();
        assert_eq!(
            first_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::EnUs))
        );
        assert_eq!(count_backspace_clicks(erasure_phase(&first_events)), 7);
        let mut expected_en: Vec<char> = "ghbdtn".chars().collect();
        expected_en.push(' ');
        assert_eq!(emitted_chars_in_layout(&first_events, Layout::EnUs), expected_en);
        assert!(
            state.token.is_empty(),
            "empty-buffer gesture must keep the token buffer empty"
        );
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "ghbdtn".to_string(),
                token_layout: Layout::EnUs,
                boundary: Some(' '),
            })
        );
        let first_len = log.snapshot().len();

        // Второй жест перекладывает слово обратно чистым relayout'ом.
        thread::sleep(Duration::from_millis(200));
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let second_events: Vec<_> = log.snapshot().into_iter().skip(first_len).collect();
        assert_eq!(
            second_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::Ru))
        );
        assert_eq!(count_backspace_clicks(erasure_phase(&second_events)), 7);
        let mut expected_ru: Vec<char> = "привет".chars().collect();
        expected_ru.push(' ');
        assert_eq!(emitted_chars(&second_events), expected_ru);
        assert!(state.token.is_empty());
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "привет".to_string(),
                token_layout: Layout::Ru,
                boundary: Some(' '),
            })
        );
    }

    #[test]
    fn completed_word_suppressed_boundary_relayouts_original() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Прогрев лексикона до suppress-окна (как в
        // suppressed_injection_performs_no_side_effects).
        let mut guard = app.lock();
        guard.process_token("ghbdtn", myswitcher_core::DecisionContext::default());
        drop(guard);

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        let warmed =
            myswitcher_platform::injection::safe_inject_text(&state.suppressor, "warmup", || {
                Ok(())
            });
        assert!(warmed.expect("warmup must not fail"));
        assert!(press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_SPACE
        ));
        assert!(state.token.is_empty());
        assert!(
            log.snapshot().is_empty(),
            "suppressed boundary must not inject anything"
        );
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "ghbdtn".to_string(),
                token_layout: Layout::EnUs,
                boundary: Some(' '),
            })
        );
        // Suppress-окно истекает до жеста.
        thread::sleep(Duration::from_millis(200));

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let mut expected: Vec<char> = "привет".chars().collect();
        expected.push(' ');
        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(emitted_chars(&events), expected);
        assert!(state.token.is_empty());
    }

    #[test]
    fn completed_word_deferred_pending_gesture_cancels_and_relayouts_original() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn_and_space_with_pending(&app, &mut controller, &mut injector, &mut state, 3);
        assert!(state.pending_replacement.is_some());
        assert!(
            state.completed_word.is_none(),
            "deferred scheduling must not record a completed word"
        );
        assert!(log.snapshot().is_empty());
        // Прямая установка записи (harness): завершённое слово-оригинал.
        state.completed_word = Some(super::CompletedWord {
            on_screen: "ghbdtn".to_string(),
            token_layout: Layout::EnUs,
            boundary: Some(' '),
        });

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(
            state.pending_replacement.is_none(),
            "the gesture must cancel the pending deferred replacement"
        );
        let mut expected: Vec<char> = "привет".chars().collect();
        expected.push(' ');
        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(count_backspace_clicks(erasure_phase(&events)), 7);
        assert_eq!(emitted_chars(&events), expected);
        assert!(state.token.is_empty());
    }

    #[test]
    fn completed_word_invalidated_by_focus_change() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_pr_space_keep(&app, &mut controller, &mut injector, &mut state);
        assert!(log.snapshot().is_empty());
        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("focus change must be handled");
        assert!(state.completed_word.is_none());
        assert!(state.token.is_empty());

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(
            log.snapshot().is_empty(),
            "gesture after focus change must be a no-op"
        );
    }

    #[test]
    fn completed_word_invalidated_by_layout_switch() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_pr_space_keep(&app, &mut controller, &mut injector, &mut state);
        assert!(log.snapshot().is_empty());

        // Внешняя смена раскладки: следующий опрос (tap Shift при пустом
        // токене) видит новую раскладку и инвалидирует запись.
        controller.current = Layout::Ru;
        state.expire_layout_cache();
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(state.completed_word.is_none());
        assert!(
            log.snapshot().is_empty(),
            "layout switch must invalidate the completed word before the gesture"
        );
    }

    #[test]
    fn completed_word_invalidated_by_backspace() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_pr_space_keep(&app, &mut controller, &mut injector, &mut state);
        assert!(press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_BACKSPACE
        ));
        assert!(
            state.completed_word.is_none(),
            "backspace must invalidate the completed word"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(
            log.snapshot().is_empty(),
            "gesture after backspace must be a no-op"
        );
    }

    #[test]
    fn completed_word_invalidated_by_mouse_press() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_pr_space_keep(&app, &mut controller, &mut injector, &mut state);
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
        )
        .expect("mouse press must be handled");
        assert!(!should_forward);
        assert!(
            state.completed_word.is_none(),
            "mouse button press must invalidate the completed word"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(
            log.snapshot().is_empty(),
            "gesture after mouse press must be a no-op"
        );
    }

    #[test]
    fn completed_word_absent_empty_buffer_is_noop() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        assert!(state.token.is_empty());
        assert!(state.completed_word.is_none());
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert!(
            log.snapshot().is_empty(),
            "empty buffer without a completed word must be a clean no-op"
        );
        assert!(state.token.is_empty());
    }

    /// M10: ConvertLastWord не-DoubleShift хоткеем по CompletedWord берёт
    /// текущий контекст окна/поля — парольное поле блокирует конвертацию,
    /// как и DoubleShift/selection-путь.
    #[test]
    fn convert_last_word_hotkey_applies_current_window_guard_for_completed_word() {
        use super::{ActiveWindowContext, CompletedWord};

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.convert_last_word = "pause".to_string();
        let app = replace_daemon_app(config, temp.path());
        assert!(
            !app.lock().hotkeys.convert_last_word.is_double_shift(),
            "test must exercise the non-DoubleShift ConvertLastWord hotkey"
        );

        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        state.completed_word = Some(CompletedWord {
            on_screen: "ghbdtn".to_string(),
            token_layout: Layout::EnUs,
            boundary: Some(' '),
        });
        state.window_context_override = Some(Some(ActiveWindowContext {
            app_name: Some("keepassxc".to_string()),
            window_class: Some("KeePassXC".to_string()),
            field_kind: FieldKind::Password,
            title: None,
        }));

        let should_forward = press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_PAUSE,
        );
        assert!(
            !should_forward,
            "ConvertLastWord hotkey must be consumed by the gesture path"
        );
        assert!(
            log.snapshot().is_empty(),
            "password field context must block CompletedWord conversion"
        );
        assert_eq!(app.lock().stats.corrected_words, 0);
        assert_eq!(
            app.lock().stats.bypassed_contexts,
            1,
            "blocked manual conversion must be recorded as a bypassed context"
        );
    }

    #[test]
    fn shift_left_held_right_tap_distinguished() {
        // Q4: правая Shift тапает при зажатой левой — отпускание правой
        // снимает только правую, левая остаётся удерживаемой.
        let mut modifiers = super::ModifierState::default();
        modifiers.update(Key::KEY_LEFTSHIFT, 1);
        modifiers.update(Key::KEY_RIGHTSHIFT, 1);
        modifiers.update(Key::KEY_RIGHTSHIFT, 0);
        assert!(modifiers.left_shift, "held left Shift must stay down after right tap");
        assert!(!modifiers.right_shift, "right Shift release must clear only the right side");
        assert!(modifiers.shift(), "left Shift held means aggregate shift is down");

        // Зеркально: левая тапает при зажатой правой — её отпускание не
        // сбрасывает правую.
        modifiers.update(Key::KEY_LEFTSHIFT, 0);
        modifiers.update(Key::KEY_RIGHTSHIFT, 1);
        modifiers.update(Key::KEY_LEFTSHIFT, 1);
        modifiers.update(Key::KEY_LEFTSHIFT, 0);
        assert!(!modifiers.left_shift, "left Shift release must clear only the left side");
        assert!(modifiers.right_shift, "held right Shift must stay down after left tap");
        assert!(modifiers.shift(), "right Shift held means aggregate shift is down");
        modifiers.update(Key::KEY_RIGHTSHIFT, 0);
        assert!(!modifiers.shift(), "aggregate shift drops once both sides are up");
    }

    #[test]
    fn shift_any_down_aggregate_true() {
        // Q4: агрегат «любая Shift удерживается» истинен, пока нажата хотя бы
        // одна из двух клавиш, и ложен только когда отпущены обе.
        let mut modifiers = super::ModifierState::default();
        assert!(!modifiers.shift(), "no Shift held");

        modifiers.update(Key::KEY_LEFTSHIFT, 1);
        assert!(modifiers.shift(), "left Shift alone must set aggregate");
        modifiers.update(Key::KEY_RIGHTSHIFT, 1);
        assert!(modifiers.shift(), "both Shifts down must keep aggregate true");
        modifiers.update(Key::KEY_LEFTSHIFT, 0);
        assert!(modifiers.shift(), "right Shift still down must keep aggregate true");
        modifiers.update(Key::KEY_RIGHTSHIFT, 0);
        assert!(!modifiers.shift(), "both Shifts released must clear aggregate");

        modifiers.update(Key::KEY_RIGHTSHIFT, 1);
        assert!(modifiers.shift(), "right Shift alone must set aggregate");
    }

    /// F15/B1 структурный хелпер: текст функции/блока верхнего уровня
    /// (до закрывающей скобки в первой колонке).
    fn block_source<'a>(source: &'a str, marker: &str) -> &'a str {
        let start = source
            .find(marker)
            .unwrap_or_else(|| panic!("marker {marker:?} not found in source"));
        let end = source[start..]
            .find("\n}\n")
            .map(|offset| start + offset + 3)
            .unwrap_or(source.len());
        &source[start..end]
    }

    #[test]
    fn f15_event_path_lock_scopes_at_most_two() {
        // F15: весь событийный путь (handle_event + фазы) берёт мьютекс
        // DaemonApp не более чем в двух местах исходника: скоуп решения на
        // границе слова (handle_word_boundary) и общий коммит результатов
        // (EventCommit::apply). Раньше монолит handle_event держал 14
        // вызовов app.lock().
        let source = include_str!("interactive.rs");
        let mut scope_count = 0usize;
        for marker in [
            "fn handle_event(",
            "fn handle_event_phases(",
            "fn prepare_event_state(",
            "fn handle_mouse_event(",
            "fn handle_modifier_gesture_phase(",
            "fn accumulate_token_input(",
            "fn handle_word_boundary(",
            "fn dispatch_boundary_conversion(",
            "fn record_failed_boundary_replacement(",
            "impl EventCommit {",
        ] {
            let body = block_source(source, marker);
            scope_count += body.matches("app.lock()").count();
        }
        assert!(
            scope_count <= 2,
            "event path must acquire DaemonApp mutex in at most two scopes, found {scope_count}"
        );
    }

    #[test]
    fn b1_keystroke_uses_snapshot() {
        // B1 структурная проверка: горячий путь жеста и накопления токена не
        // берёт мьютекс DaemonApp, не пересобирает SplitShiftTimings и не
        // клонирует HotkeyBindings на каждом событии.
        let source = include_str!("interactive.rs");
        for marker in [
            "fn handle_modifier_gesture_phase(",
            "fn accumulate_token_input(",
        ] {
            let body = block_source(source, marker);
            assert!(
                !body.contains("app.lock()"),
                "{marker} must not lock the DaemonApp config mutex"
            );
            assert!(
                !body.contains("SplitShiftTimings::from_config"),
                "{marker} must not rebuild SplitShiftTimings per keystroke"
            );
            assert!(
                !body.contains("hotkeys.clone()"),
                "{marker} must not clone HotkeyBindings per keystroke"
            );
            assert!(
                !body.contains("guard.config"),
                "{marker} must not read config via the DaemonApp mutex"
            );
        }
        let event_body = block_source(source, "fn handle_event(");
        assert!(
            event_body.contains("state.hotkey_snapshot(&app)"),
            "handle_event must load the Arc<HotkeySnapshot> handle"
        );
        assert!(!event_body.contains("SplitShiftTimings::from_config"));

        // B1 поведенческая проверка: снимок собирается один раз; события
        // клонируют тот же Arc<HotkeySnapshot> и не видят прямую правку
        // конфига под мьютексом DaemonApp (без reload/sync).
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        assert!(state.sync_hotkey_snapshot(&app));
        let snapshot_before = state
            .hotkey_snapshot
            .as_ref()
            .expect("snapshot must be initialized")
            .load();
        {
            let mut guard = app.lock();
            guard.config.hotkeys.timings.splitshift_window_ms = 0;
            guard.config.features.double_shift_enabled = false;
        }
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        let snapshot_after = state
            .hotkey_snapshot
            .as_ref()
            .expect("snapshot must stay initialized")
            .load();
        assert!(
            Arc::ptr_eq(&snapshot_before, &snapshot_after),
            "keystrokes must only clone the same Arc<HotkeySnapshot>"
        );
        assert_eq!(
            snapshot_after.splitshift_timings.window,
            Duration::from_millis(5000)
        );
        assert!(snapshot_after.features.double_shift_enabled);

        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(2));
        second_shift_tap(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            state.token, "привет",
            "gesture must use the snapshot, not the mutated DaemonApp config"
        );
    }

    #[test]
    fn reload_swaps_hotkeys_snapshot() {
        use myswitcher_ipc::{ClientRequest, DaemonResponse};

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let paths = test_daemon_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        // Стартовый конфиг: окно DoubleShift 5000 мс, min_gap 1 мс — пауза
        // 50 мс между тапами жест пропускает.
        let mut initial = AppConfig::default();
        initial.hotkeys.timings.splitshift_window_ms = 5000;
        initial.hotkeys.timings.splitshift_min_gap_ms = 1;
        initial.hotkeys.timings.splitshift_hold_cancel_ms = 5000;
        initial.save(&paths.config_path).expect("save initial config");
        let app = Arc::new(Mutex::new(
            DaemonApp::from_config(
                initial,
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));
        let mut state = RuntimeState::new(Layout::EnUs);
        // Стартовый снимок (как на старте бэкенд-цикла).
        assert!(state.sync_hotkey_snapshot(&app));
        let initial_snapshot = state
            .hotkey_snapshot
            .as_ref()
            .expect("snapshot must be initialized")
            .load();
        assert_eq!(
            initial_snapshot.splitshift_timings.window,
            Duration::from_millis(5000)
        );

        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);

        // ReloadConfig: окно сжато до 10 мс — пауза 50 мс больше не жест.
        let mut tight = AppConfig::default();
        tight.hotkeys.timings.splitshift_window_ms = 10;
        tight.hotkeys.timings.splitshift_min_gap_ms = 1;
        tight.hotkeys.timings.splitshift_hold_cancel_ms = 5000;
        tight.save(&paths.config_path).expect("save tight config");
        let (response, _dirty) = app.lock().handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(
            matches!(response, DaemonResponse::Ack { .. }),
            "reload must be acknowledged: {response:?}"
        );
        assert_eq!(app.lock().config.hotkeys.timings.splitshift_window_ms, 10);

        // Цикл бэкенда подменяет снимок, не перезапуская демон.
        let before = state
            .hotkey_snapshot
            .as_ref()
            .expect("snapshot must be initialized")
            .load();
        assert!(
            state.sync_hotkey_snapshot(&app),
            "reload must swap the hotkey snapshot"
        );
        let after = state
            .hotkey_snapshot
            .as_ref()
            .expect("snapshot must stay initialized")
            .load();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(
            after.splitshift_timings.window,
            Duration::from_millis(10)
        );

        // Тап + пауза 50 мс + второй тап: при новом окне 10 мс жеста нет
        // (старый снимок с окном 5000 мс принял бы паузу 50 мс).
        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(50));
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
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("late second tap release must be handled");
        assert!(
            log.snapshot().is_empty(),
            "reloaded 10 ms window must reject a 50 ms gap"
        );
        assert_eq!(state.token, "ghbdtn");

        // Возврат к широкому окну тем же ReloadConfig: та же пауза 50 мс
        // снова признаётся жестом — без перезапуска.
        state.cancel_shift_gestures();
        let mut wide = AppConfig::default();
        wide.hotkeys.timings.splitshift_window_ms = 5000;
        wide.hotkeys.timings.splitshift_min_gap_ms = 1;
        wide.hotkeys.timings.splitshift_hold_cancel_ms = 5000;
        wide.save(&paths.config_path).expect("save wide config");
        let (response, _dirty) = app.lock().handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert!(state.sync_hotkey_snapshot(&app));
        assert_eq!(
            state
                .hotkey_snapshot
                .as_ref()
                .expect("snapshot")
                .load()
                .splitshift_timings
                .window,
            Duration::from_millis(5000)
        );
        shift_tap(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Duration::from_millis(2),
        );
        thread::sleep(Duration::from_millis(50));
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap press after reload must be handled");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second tap release after reload must be handled");
        assert_eq!(
            state.token, "привет",
            "wide window from reloaded snapshot must accept the 50 ms gap"
        );
        assert!(log
            .snapshot()
            .iter()
            .any(|event| matches!(event, RecordedEvent::SwitchTo(Layout::Ru))));
    }

    /// Таблица среза приклеенной пунктуации и дефиса:
    /// граничные и ручные DoubleShift-сценарии; каждый кейс — бывший
    /// отдельный тест.
    #[test]
    fn glued_punct_matrix() {
        run_named_cases(&[
            (
                "split_trailing_hyphen_slices_exactly_one_dash",
                split_trailing_hyphen_slices_exactly_one_dash,
            ),
            (
                "trailing_hyphen_is_sliced_from_finalized_word",
                trailing_hyphen_is_sliced_from_finalized_word,
            ),
            (
                "gf01_split_trailing_glued_punct_peels_only_in_enus",
                gf01_split_trailing_glued_punct_peels_only_in_enus,
            ),
            (
                "gf01_glued_comma_word_converts_prefix_at_boundary",
                gf01_glued_comma_word_converts_prefix_at_boundary,
            ),
            (
                "gf01_short_glued_prefix_converts_at_boundary",
                gf01_short_glued_prefix_converts_at_boundary,
            ),
            (
                "gf01_too_short_glued_prefix_is_not_injected",
                gf01_too_short_glued_prefix_is_not_injected,
            ),
            (
                "gf01_pair_token_still_converts_as_whole",
                gf01_pair_token_still_converts_as_whole,
            ),
            (
                "gf01_doubleshift_on_glued_comma_converts_prefix_only",
                gf01_doubleshift_on_glued_comma_converts_prefix_only,
            ),
            (
                "x2_double_shift_toggle_preserves_glued_suffix",
                x2_double_shift_toggle_preserves_glued_suffix,
            ),
            (
                "gf01_doubleshift_on_ru_token_with_dot_letter_converts_whole",
                gf01_doubleshift_on_ru_token_with_dot_letter_converts_whole,
            ),
            (
                "gf01_doubleshift_on_short_glued_comma_converts_prefix",
                gf01_doubleshift_on_short_glued_comma_converts_prefix,
            ),
            (
                "gf01_doubleshift_on_punctuation_only_token_converts_whole_token",
                gf01_doubleshift_on_punctuation_only_token_converts_whole_token,
            ),
            (
                "k2_word_ending_yu_doubleshift_converts_whole_word",
                k2_word_ending_yu_doubleshift_converts_whole_word,
            ),
            (
                "k2_word_ending_be_doubleshift_converts_whole_word",
                k2_word_ending_be_doubleshift_converts_whole_word,
            ),
            (
                "token_without_trailing_hyphen_keeps_plain_boundary_behavior",
                token_without_trailing_hyphen_keeps_plain_boundary_behavior,
            ),
            (
                "token_of_only_hyphen_is_dropped_without_conversion",
                token_of_only_hyphen_is_dropped_without_conversion,
            ),
            (
                "double_shift_converts_word_sliced_of_trailing_hyphen",
                double_shift_converts_word_sliced_of_trailing_hyphen,
            ),
        ]);
    }

    /// Таблица T1.6 (c)/T3 (a): внешняя смена раскладки, TTL-кэш и ошибки
    /// опроса на границе и в середине токена; каждый кейс — бывший
    /// отдельный тест.
    #[test]
    fn layout_sync_matrix() {
        run_named_cases(&[
            (
                "mid_token_external_layout_change_resets_token",
                mid_token_external_layout_change_resets_token,
            ),
            (
                "sync_layout_with_fresh_cache_skips_external_poll",
                sync_layout_with_fresh_cache_skips_external_poll,
            ),
            (
                "sync_layout_repolls_after_cache_ttl_expiry",
                sync_layout_repolls_after_cache_ttl_expiry,
            ),
            (
                "sync_layout_error_never_caches_fallback",
                sync_layout_error_never_caches_fallback,
            ),
            (
                "layout_error_at_boundary_aborts_replacement_and_resets_token",
                layout_error_at_boundary_aborts_replacement_and_resets_token,
            ),
            (
                "layout_error_mid_token_clears_token",
                layout_error_mid_token_clears_token,
            ),
            (
                "layout_poll_success_path_unchanged",
                layout_poll_success_path_unchanged,
            ),
            (
                "boundary_forced_layout_poll_resets_token_on_external_change",
                boundary_forced_layout_poll_resets_token_on_external_change,
            ),
        ]);
    }

    /// Таблица replace-prefix/K12c/verify/K6/K11/T1.4: учёт общего префикса,
    /// LED-факт CapsLock, verify-ретраи и батч-инъекция; каждый кейс —
    /// бывший отдельный тест.
    #[test]
    fn replace_verify_matrix() {
        run_named_cases(&[
            (
                "replace_last_token_erases_only_past_common_prefix",
                replace_last_token_erases_only_past_common_prefix,
            ),
            (
                "replace_last_token_zero_prefix_erases_whole_token",
                replace_last_token_zero_prefix_erases_whole_token,
            ),
            (
                "replace_last_token_boundary_shares_prefix_accounting",
                replace_last_token_boundary_shares_prefix_accounting,
            ),
            (
                "replace_last_token_sends_no_backspaces_when_old_is_prefix_of_new",
                replace_last_token_sends_no_backspaces_when_old_is_prefix_of_new,
            ),
            (
                "replace_last_token_retypes_nothing_when_new_is_prefix_of_old",
                replace_last_token_retypes_nothing_when_new_is_prefix_of_old,
            ),
            (
                "injection_caps_lock_prefers_led_fact_over_tracked",
                injection_caps_lock_prefers_led_fact_over_tracked,
            ),
            (
                "injection_caps_lock_falls_back_to_tracked_without_led_fact",
                injection_caps_lock_falls_back_to_tracked_without_led_fact,
            ),
            (
                "boundary_replacement_injects_with_led_fact_not_tracked_caps",
                boundary_replacement_injects_with_led_fact_not_tracked_caps,
            ),
            (
                "verify_poll_delay_grows_from_10_to_50_ms_and_caps",
                verify_poll_delay_grows_from_10_to_50_ms_and_caps,
            ),
            (
                "verify_retry_performs_replacement_when_first_switch_does_not_apply",
                verify_retry_performs_replacement_when_first_switch_does_not_apply,
            ),
            (
                "verify_exhaustion_cancels_replacement_without_any_injection",
                verify_exhaustion_cancels_replacement_without_any_injection,
            ),
            (
                "verify_exhaustion_sets_last_error_and_counts_backend_failure",
                verify_exhaustion_sets_last_error_and_counts_backend_failure,
            ),
            (
                "replace_last_token_defers_when_presses_arrived_after_decision",
                replace_last_token_defers_when_presses_arrived_after_decision,
            ),
            (
                "replace_last_token_defers_when_presses_arrive_during_layout_verify",
                replace_last_token_defers_when_presses_arrive_during_layout_verify,
            ),
            (
                "replace_last_token_proceeds_on_race_for_manual_policy",
                replace_last_token_proceeds_on_race_for_manual_policy,
            ),
            (
                "replace_last_token_proceeds_on_race_during_layout_verify_for_manual_policy",
                replace_last_token_proceeds_on_race_during_layout_verify_for_manual_policy,
            ),
            (
                "replace_last_token_erases_whole_phase_in_one_batch",
                replace_last_token_erases_whole_phase_in_one_batch,
            ),
            (
                "replace_last_token_retypes_in_one_batch_with_exact_keystrokes",
                replace_last_token_retypes_in_one_batch_with_exact_keystrokes,
            ),
        ]);
    }

    /// Таблица K1/K6/M4: отложенная замена, честный исход подавления,
    /// idle-таймаут против порога отказов и учёт press'ов; каждый кейс —
    /// бывший отдельный тест.
    #[test]
    fn deferred_replacement_matrix() {
        run_named_cases(&[
            (
                "pending_input_events_postpone_boundary_replacement",
                pending_input_events_postpone_boundary_replacement,
            ),
            (
                "deferred_replacement_runs_at_next_silence",
                deferred_replacement_runs_at_next_silence,
            ),
            (
                "deferred_replacement_carries_peel_fields_faithfully",
                deferred_replacement_carries_peel_fields_faithfully,
            ),
            (
                "deferred_replacement_cancelled_by_continued_typing",
                deferred_replacement_cancelled_by_continued_typing,
            ),
            (
                "suppressed_injection_performs_no_side_effects",
                suppressed_injection_performs_no_side_effects,
            ),
            (
                "idle_timeout_alone_does_not_touch_last_error_or_recovery",
                idle_timeout_alone_does_not_touch_last_error_or_recovery,
            ),
            (
                "failure_threshold_still_sets_last_error_and_attempts_recovery",
                failure_threshold_still_sets_last_error_and_attempts_recovery,
            ),
            (
                "event_queue_counts_presses_per_batch",
                event_queue_counts_presses_per_batch,
            ),
            (
                "deferred_replacement_postponed_when_presses_race_the_window",
                deferred_replacement_postponed_when_presses_race_the_window,
            ),
            (
                "deferred_replacement_gives_up_failed_after_two_postponements",
                deferred_replacement_gives_up_failed_after_two_postponements,
            ),
            (
                "deferred_execution_blocked_by_pending_batch_even_when_delta_zero",
                deferred_execution_blocked_by_pending_batch_even_when_delta_zero,
            ),
            (
                "boundary_defers_on_press_counted_during_layout_poll",
                boundary_defers_on_press_counted_during_layout_poll,
            ),
            (
                "deferred_replacement_cancelled_by_typing_counts_nothing",
                deferred_replacement_cancelled_by_typing_counts_nothing,
            ),
            (
                "deferred_replacement_applied_counts_exactly_once",
                deferred_replacement_applied_counts_exactly_once,
            ),
        ]);
    }

    /// M8/M9/M11: один шаг grab-режима как в run_backend_loop —
    /// handle_event и при should_forward=true пересылка события в инжектор.
    fn grab_event(
        app: &Arc<Mutex<DaemonApp>>,
        controller: &mut RecordingLayoutController,
        injector: &mut RecordingInjector,
        state: &mut RuntimeState,
        event: PlatformInputEvent,
    ) -> Result<bool> {
        let should_forward = handle_event(app.clone(), controller, injector, state, event)?;
        if should_forward && !state.passive_capture {
            super::forward_event(injector, event)?;
        }
        Ok(should_forward)
    }

    /// M9: каждый переадресованный модификатор обязан получить симметричное
    /// отпускание (иначе он «залипает» в композиторе).
    fn assert_modifier_forwarding_symmetric(events: &[RecordedEvent]) {
        let mut presses = Vec::new();
        let mut releases = Vec::new();
        for event in events {
            match *event {
                RecordedEvent::EmitKeyPress(code) if is_modifier_key(Key::new(code)) => {
                    presses.push(code);
                }
                RecordedEvent::EmitKeyRelease(code) if is_modifier_key(Key::new(code)) => {
                    releases.push(code);
                }
                _ => {}
            }
        }
        presses.sort_unstable();
        releases.sort_unstable();
        assert_eq!(
            presses, releases,
            "every forwarded modifier press must have a matching release: {events:?}"
        );
    }

    /// M8: grab-режим — нажатие второго тапа DoubleShift не проглатывается:
    /// удержание (Cancelled) и чужая клавиша получают симметричные
    /// press/release через инжектор, а валидный тап конвертирует в нижнем
    /// регистре с отпусканием Shift ДО инъекции (без stuck Shift/uppercase).
    #[test]
    fn grab_mode_held_second_shift_is_forwarded_and_released() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Валидный двойной тап: первый тап и нажатие второго уходят в систему,
        // отпускание второго — ДО конвертации; слово остаётся нижним регистром.
        for key in [
            Key::KEY_G,
            Key::KEY_H,
            Key::KEY_B,
            Key::KEY_D,
            Key::KEY_T,
            Key::KEY_N,
        ] {
            assert!(grab_event(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                PlatformInputEvent::KeyPress { key },
            )
            .expect("letter press must be handled"));
        }
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("first shift press must be handled"));
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("first shift release must be handled"));
        thread::sleep(Duration::from_millis(2));
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second shift press must be handled");
        let shift_presses = |events: &[RecordedEvent]| {
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        RecordedEvent::EmitKeyPress(code)
                            if *code == Key::KEY_LEFTSHIFT.code()
                    )
                })
                .count()
        };
        let shift_releases = |events: &[RecordedEvent]| {
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        RecordedEvent::EmitKeyRelease(code)
                            if *code == Key::KEY_LEFTSHIFT.code()
                    )
                })
                .count()
        };
        let events = log.snapshot();
        assert_eq!(
            shift_presses(&events),
            2,
            "grab mode must forward second Shift press: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(_))),
            "conversion must wait for the second tap release"
        );
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second shift release must be handled");
        let events = log.snapshot();
        assert_eq!(
            shift_releases(&events),
            2,
            "second Shift release must be forwarded symmetrically: {events:?}"
        );
        assert_modifier_forwarding_symmetric(&events);
        let last_shift_release = events
            .iter()
            .rposition(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyRelease(code)
                        if *code == Key::KEY_LEFTSHIFT.code()
                )
            })
            .expect("second Shift release must be emitted");
        let switch_index = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(_)))
            .expect("valid tap must trigger conversion");
        assert!(
            last_shift_release < switch_index,
            "Shift release must reach the compositor before conversion injection"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        let all_strokes_unshifted = events.iter().all(|event| match event {
            RecordedEvent::EmitKeystrokes(strokes) => strokes.iter().all(|stroke| !stroke.shift),
            _ => true,
        });
        assert!(
            all_strokes_unshifted,
            "grab-mode valid tap must convert lowercase: {events:?}"
        );
        assert!(!state.modifiers.shift(), "Shift must not stay stuck");
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);

        // Удержание второго тапа >= hold_cancel (Cancelled): press и release
        // доходят до системы, конвертации нет, Shift не залип.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let mut config = loose_timings_config();
        config.hotkeys.timings.splitshift_hold_cancel_ms = 1;
        let app = replace_daemon_app(config, temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        ] {
            grab_event(&app, &mut controller, &mut injector, &mut state, event)
                .expect("first tap must be handled");
        }
        thread::sleep(Duration::from_millis(2));
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("held second shift press must be handled");
        thread::sleep(Duration::from_millis(5));
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("held second shift release must be handled");
        let events = log.snapshot();
        assert_eq!(shift_presses(&events), 2, "held Shift press must be forwarded: {events:?}");
        assert_eq!(shift_releases(&events), 2, "held Shift release must be forwarded: {events:?}");
        assert_modifier_forwarding_symmetric(&events);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(_))),
            "held second tap must not convert"
        );
        assert!(!state.modifiers.shift());
        assert_eq!(state.token, "");
        assert!(state.forwarded_double_shift_taps.is_empty());

        // Чужая клавиша при удержании второго тапа снимает pending-жест, но
        // физические press/release Shift всё равно доходят до системы.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        ] {
            grab_event(&app, &mut controller, &mut injector, &mut state, event)
                .expect("first tap must be handled");
        }
        thread::sleep(Duration::from_millis(2));
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second shift press must be handled");
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_X },
        )
        .expect("letter press must be handled"));
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("second shift release must be handled");
        let events = log.snapshot();
        assert_eq!(shift_presses(&events), 2, "pending Shift press must be forwarded: {events:?}");
        assert_eq!(shift_releases(&events), 2, "pending Shift release must be forwarded: {events:?}");
        assert_modifier_forwarding_symmetric(&events);
        assert!(events.iter().any(|event| matches!(
            event,
            RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_X.code()
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(_))),
            "cancelled pending gesture must not convert"
        );
        assert!(!state.modifiers.shift());
        assert!(state.forwarded_double_shift_taps.is_empty());
    }

    /// M9: grab-режим — ModifierChord (Alt+Shift) не глотает отпускание уже
    /// переадресованного модификатора; каждый forwarded press имеет release,
    /// действие и его ошибка не оставляют залипших модификаторов, следующий
    /// ввод идёт без stuck/shifted.
    #[test]
    fn grab_mode_modifier_chord_releases_forwarded_modifiers() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Alt нажат первым — переадресован системе (обычный модификатор).
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTALT,
            },
        )
        .expect("alt press must be handled"));
        // Shift завершает аккорд Alt+Shift (switch_layout) — действие выполнено.
        assert!(!grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("chord shift press must be handled"));
        assert!(log
            .snapshot()
            .iter()
            .any(|event| matches!(event, RecordedEvent::SwitchTo(Layout::Ru))));
        // Отпускания: потреблённый Shift и переадресованный Alt.
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift release must be handled");
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTALT,
            },
        )
        .expect("alt release must be handled"));
        let events = log.snapshot();
        assert_modifier_forwarding_symmetric(&events);
        assert!(
            events.iter().any(|event| matches!(
                event,
                RecordedEvent::EmitKeyRelease(code) if *code == Key::KEY_LEFTALT.code()
            )),
            "forwarded Alt must be released in the system: {events:?}"
        );
        let modifiers = state.hotkey_modifiers();
        assert_eq!(modifiers, crate::hotkeys::HotkeyModifiers::default());

        // Следующий ввод не залип и не сдвинут (раскладка переключена в Ru).
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
        )
        .expect("subsequent key must be handled"));
        assert_eq!(state.token, "ф", "subsequent input must not be shifted");
        assert_modifier_forwarding_symmetric(&log.snapshot());

        // Error-путь: switch_to падает после того, как Alt уже переадресован.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        controller.fail_switches = true;
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTALT,
            },
        )
        .expect("alt press must be handled"));
        let error = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect_err("failing switch_to must surface as hotkey error");
        assert!(error.to_string().contains("layout switch failed"));
        // Ошибка цикла не должна оставить ни одного залипшего модификатора.
        grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift release must be handled");
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTALT,
            },
        )
        .expect("alt release must be handled"));
        let events = log.snapshot();
        assert_modifier_forwarding_symmetric(&events);
        assert_eq!(
            state.hotkey_modifiers(),
            crate::hotkeys::HotkeyModifiers::default()
        );
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
        )
        .expect("post-error key must be handled"));
        assert_eq!(state.token, "a", "post-error input must not be shifted");
        assert_modifier_forwarding_symmetric(&log.snapshot());
    }

    /// M11: автоповтор (KeyRepeat) хоткейной клавиши не перезапускает
    /// действие (ToggleAuto переключается ровно один раз), но повтор всё ещё
    /// переадресуется как обычный ввод и считается press-статистикой.
    #[test]
    fn key_repeat_does_not_retrigger_hotkey_action() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        assert!(app.lock().auto_switch);
        let mut state = RuntimeState::new(Layout::EnUs);
        state.passive_capture = false;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Ctrl+Shift+Space (дефолтный toggle_auto): свежий press переключает
        // auto_switch один раз.
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTCTRL,
            },
        )
        .expect("ctrl press must be handled"));
        assert!(grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
        )
        .expect("shift press must be handled"));
        assert!(!grab_event(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress {
                key: Key::KEY_SPACE,
            },
        )
        .expect("hotkey space press must be handled"));
        assert!(!app.lock().auto_switch, "fresh hotkey press must flip auto_switch once");
        assert!(!app.lock().config.general.auto_switch);

        let events_before = log.snapshot().len();
        for _ in 0..3 {
            assert!(
                grab_event(
                    &app,
                    &mut controller,
                    &mut injector,
                    &mut state,
                    PlatformInputEvent::KeyRepeat {
                        key: Key::KEY_SPACE,
                    },
                )
                .expect("repeat must be handled"),
                "KeyRepeat must still be forwarded as normal key input"
            );
        }
        assert!(
            !app.lock().auto_switch,
            "KeyRepeat must not re-run ToggleAuto"
        );
        assert!(!app.lock().config.general.auto_switch);
        assert_eq!(
            app.lock().stats.total_keystrokes,
            6,
            "press + repeats must keep press-phase keystroke statistics"
        );
        let events = log.snapshot();
        let repeat_events = &events[events_before..];
        let repeated_presses = repeat_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_SPACE.code()
                )
            })
            .count();
        let repeated_releases = repeat_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyRelease(code) if *code == Key::KEY_SPACE.code()
                )
            })
            .count();
        assert_eq!(repeated_presses, 3, "each repeat must forward a press: {events:?}");
        assert_eq!(repeated_releases, 3, "each repeat must forward a release: {events:?}");
    }

    // --- L3: ожидание отпускания физически зажатых клавиш перед заменой ---

    #[test]
    fn held_boundary_space_waits_for_physical_release() {
        // физический пробел ещё зажат в
        // момент границы — замена с boundary Some(' ') не должна инжектить до
        // его отпускания; после release из другого потока (через ~30 мс)
        // инъекция проходит целиком, включая хвостовой пробел.
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));
        let held = HeldKeys::new();
        held.record(Key::KEY_SPACE, true);

        let started = Instant::now();
        thread::scope(|scope| {
            let release_log = log.clone();
            let release_held = &held;
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(30));
                assert!(
                    release_log.snapshot().is_empty(),
                    "replacement must not inject before the physical space is released"
                );
                release_held.record(Key::KEY_SPACE, false);
            });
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
                physical_held_keys: Some(&held),
            })
            .expect("replacement must succeed after the physical space is released");
        });

        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(15),
            "replacement must wait for physical space release: {elapsed:?}"
        );
        assert!(!held.is_held(Key::KEY_SPACE));
        let events = log.snapshot();
        let chars = emitted_chars(&events);
        assert_eq!(chars, "привет ".chars().collect::<Vec<char>>());
        assert_eq!(
            chars.last(),
            Some(&' '),
            "trailing boundary space must be present after release wait"
        );
    }

    #[test]
    fn held_key_wait_timeout_defers_auto_boundary() {
        // L3: клавиша так и не отпущена — auto-граница (Defer) получает
        // HeldKeysTimeout, который мапится в Deferred и ставит
        // pending_replacement; до layout switch/backspace/инъекции дело не
        // доходит. Deferred из HeldKeysTimeout повторяется на тике с
        // retries+1 и терминально Failed на пределе (без вечного цикла).
        let mapped = super::outcome_from_replace_result(&Err(anyhow::anyhow!(
            HeldKeysTimeout { waited_ms: 250 }
        )));
        assert_eq!(
            mapped,
            crate::app::ReplacementOutcome::Deferred,
            "HeldKeysTimeout must map to ReplacementOutcome::Deferred"
        );

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        assert!(state.passive_capture);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        state.held_keys.record(Key::KEY_SPACE, true);

        let started = Instant::now();
        let should_forward = press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_SPACE,
        );
        let elapsed = started.elapsed();
        assert!(should_forward, "boundary space must still be forwarded");
        assert!(
            elapsed >= Duration::from_millis(200),
            "auto boundary must wait the bounded timeout before deferring: {elapsed:?}"
        );
        assert!(state.token.is_empty());
        assert!(
            state.completed_word.is_none(),
            "deferred boundary must not record a completed word"
        );
        let pending = state
            .pending_replacement
            .as_ref()
            .expect("HeldKeysTimeout must defer into pending_replacement");
        assert_eq!(pending.original_token, "ghbdtn");
        assert_eq!(pending.boundary, ' ');
        assert_eq!(pending.replacement, "привет");
        assert_eq!(pending.retries, 0);
        assert!(
            log.snapshot().is_empty(),
            "timed-out defer must not inject/switch/erase: {:?}",
            log.snapshot()
        );
        {
            let guard = app.lock();
            assert_eq!(guard.stats.corrected_words, 0);
            assert_eq!(guard.active_layout, Layout::EnUs);
            assert_eq!(guard.sounds_spawned, 0);
            assert!(guard.last_error.is_none());
        }
        assert!(state.take_recent_false_positive().is_none());

        // Bounded retries для Deferred из HeldKeysTimeout: два тика тишины с
        // всё ещё зажатой клавишей — второй даёт терминальный Failed.
        let pending_batches = Arc::new(AtomicUsize::new(0));
        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &pending_batches,
        )
        .expect("first held-key postponement must be swallowed");
        assert!(
            state.pending_replacement.is_some(),
            "first postponement must re-queue with retries+1"
        );
        assert_eq!(
            state
                .pending_replacement
                .as_ref()
                .map(|deferred| deferred.retries),
            Some(1)
        );
        execute_deferred_replacement(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            &pending_batches,
        )
        .expect("second held-key postponement must be swallowed");
        assert!(
            state.pending_replacement.is_none(),
            "second postponement must hit the bounded cap, not loop"
        );
        {
            let guard = app.lock();
            assert_eq!(guard.stats.corrected_words, 0);
            assert_eq!(guard.stats.failed_replacements, 1);
            assert_eq!(guard.active_layout, Layout::EnUs);
            assert_eq!(
                guard.last_error.as_deref(),
                Some("deferred replacement postponed 2 times; giving up until the word is retyped")
            );
        }
        assert!(
            log.snapshot().is_empty(),
            "bounded held-key postponements must never inject/backspace: {:?}",
            log.snapshot()
        );
    }

    #[test]
    fn manual_held_key_wait_timeout_proceeds_with_warning() {
        // L3: manual-путь (RacePolicy::Proceed, DoubleShift/hotkey) при
        // зажатой клавише после таймаута не зависает и не теряет действие
        // пользователя — продолжает инъекцию полной замены с границей.
        let log = EventLog::default();
        let mut injector = RecordingInjector::batched(log.clone());
        let mut controller = RecordingLayoutController::new(log.clone());
        let suppressor = InjectionSuppressor::new();
        let counter = Arc::new(AtomicU64::new(0));
        let held = HeldKeys::new();
        held.record(Key::KEY_SPACE, true);

        let started = Instant::now();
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
            race_policy: RacePolicy::Proceed,
            physical_held_keys: Some(&held),
        })
        .expect("manual replacement must proceed after the wait timeout");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(200),
            "manual path must still wait the bounded timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "manual path must not hang past the timeout: {elapsed:?}"
        );
        assert!(held.is_held(Key::KEY_SPACE));
        let events = log.snapshot();
        assert_eq!(count_backspace_clicks(&events), 7);
        assert_eq!(
            emitted_chars(&events),
            "привет ".chars().collect::<Vec<char>>()
        );
    }

    #[test]
    fn auto_boundary_space_kept_before_double_shift_toggle() {
        // Регрессия инварианта CompletedWord: после auto-границы с пробелом
        // (пробел реально введён в хвосте) запись хранит boundary Some(' ');
        // последующий DoubleShift планирует замену с этой границей и стирает
        // ровно слово+пробел (7 backspace на «привет »), перенабирая
        // replacement+пробел — без лишнего backspace, съедающего символ перед
        // словом.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        assert!(press_key(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Key::KEY_SPACE
        ));

        let boundary_events = log.snapshot();
        assert_eq!(count_backspace_clicks(&boundary_events), 7);
        assert_eq!(
            emitted_chars(&boundary_events),
            "привет ".chars().collect::<Vec<char>>(),
            "auto boundary must inject full replacement plus trailing space"
        );
        assert_eq!(
            state.completed_word,
            Some(super::CompletedWord {
                on_screen: "привет".to_string(),
                token_layout: Layout::Ru,
                boundary: Some(' '),
            }),
            "completed word must keep the emitted space as its boundary"
        );
        let boundary_len = boundary_events.len();
        thread::sleep(Duration::from_millis(200));

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        let toggle_events: Vec<_> = log
            .snapshot()
            .into_iter()
            .skip(boundary_len)
            .collect();
        assert_eq!(
            toggle_events.first(),
            Some(&RecordedEvent::SwitchTo(Layout::EnUs)),
            "DoubleShift on completed word must relayout to EnUs"
        );
        assert_eq!(
            count_backspace_clicks(erasure_phase(&toggle_events)),
            7,
            "must erase exactly 6 letters + 1 boundary space, no extra backspace"
        );
        assert_eq!(
            emitted_chars_in_layout(&toggle_events, Layout::EnUs),
            "ghbdtn ".chars().collect::<Vec<char>>(),
            "relayout must retype replacement plus preserved trailing space"
        );
        assert_eq!(
            state.completed_word.as_ref().map(|word| word.boundary),
            Some(Some(' ')),
            "toggled completed word must keep boundary Some(' ')"
        );
    }

    // --- L3/E: дублирующие узлы мыши (event4 Mouse + event5 Touchpad) ---

    #[test]
    fn duplicate_mouse_press_does_not_reset_drag_motion() {
        // L3: second press той же кнопки от дублирующего узла — no-op для
        // трекера: не сбрасывает накопленное движение, не чистит токен и не
        // портит маркер drag-end; отпускание всё ещё распознаётся как drag.
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
        )
        .expect("first mouse press must be handled");
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MouseDragMotion {
                button: MouseButton::Left,
            },
        )
        .expect("drag motion must be handled");
        state.token = "keep".to_string();
        state.mouse_drag_end = None;

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
        )
        .expect("duplicate mouse press must be handled");
        assert_eq!(
            state.token, "keep",
            "duplicate node press must not clear the token buffer"
        );
        assert!(
            state.selection_gesture.moved,
            "duplicate node press must not reset accumulated drag motion"
        );
        assert!(state.selection_gesture.is_held(MouseButton::Left));

        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        )
        .expect("release must be handled");
        assert!(
            state.mouse_drag_end.is_some(),
            "drag gesture must still complete after a duplicate press"
        );
    }

    #[test]
    fn duplicate_touchpad_node_release_preserves_double_click() {
        // L3: дубль release второго узла в пределах 50 мс игнорируется и не
        // закрывает пару двойного клика (last_click_end сохраняется);
        // непарное отпускание вне окна 50 мс по-прежнему закрывает пару.
        let base = Instant::now();
        let fresh = || SelectionGestureTracker {
            held: None,
            moved: false,
            last_click_end: None,
            last_matched_release: None,
        };

        let mut tracker = fresh();
        assert!(tracker.on_press(MouseButton::Left));
        assert!(!tracker.on_release(MouseButton::Left, base));
        assert!(!tracker.on_release(
            MouseButton::Left,
            base + Duration::from_millis(1)
        ));
        assert_eq!(
            tracker.last_click_end,
            Some((MouseButton::Left, base)),
            "duplicate node release must not clear the first click pair"
        );
        assert!(tracker.on_press(MouseButton::Left));
        assert!(
            tracker.on_release(MouseButton::Left, base + Duration::from_millis(100)),
            "second click within 600 ms must still count as double click"
        );

        // Быстрый настоящий двойной клик: второй press сразу после release
        // (в пределах 50 мс) не подавляется дедупликацией дублей узлов.
        let mut tracker = fresh();
        assert!(tracker.on_press(MouseButton::Left));
        assert!(!tracker.on_release(MouseButton::Left, base));
        assert!(tracker.on_press(MouseButton::Left));
        assert!(
            tracker.on_release(MouseButton::Left, base + Duration::from_millis(10)),
            "rapid second click after release must stay a double click"
        );

        let mut tracker = fresh();
        assert!(tracker.on_press(MouseButton::Left));
        assert!(!tracker.on_release(MouseButton::Left, base));
        assert!(!tracker.on_release(
            MouseButton::Left,
            base + Duration::from_millis(60)
        ));
        assert_eq!(
            tracker.last_click_end, None,
            "unmatched release beyond 50 ms must still close the pair"
        );
        assert!(tracker.on_press(MouseButton::Left));
        assert!(
            !tracker.on_release(MouseButton::Left, base + Duration::from_millis(100)),
            "ordinary click after a closed pair must not be a double click"
        );
    }

    #[test]
    fn held_keys_wait_until_released_polls_and_times_out() {
        let held = HeldKeys::new();
        let immediate = held.wait_until_released(&[Key::KEY_SPACE], Duration::from_millis(50));
        assert!(
            immediate < Duration::from_millis(10),
            "unheld keys must return immediately: {immediate:?}"
        );
        assert_eq!(
            held.wait_until_released(&[], Duration::from_millis(50)),
            Duration::ZERO,
            "empty key set must not wait"
        );

        held.record(Key::KEY_SPACE, true);
        assert!(held.is_held(Key::KEY_SPACE));
        let timed_out = held.wait_until_released(&[Key::KEY_SPACE], Duration::from_millis(30));
        assert!(
            timed_out >= Duration::from_millis(20),
            "wait must poll until the timeout: {timed_out:?}"
        );
        assert!(
            timed_out < Duration::from_millis(500),
            "wait must stay bounded by the timeout: {timed_out:?}"
        );
        assert!(held.is_held(Key::KEY_SPACE));

        let shared = HeldKeys::new();
        shared.record(Key::KEY_SPACE, true);
        thread::scope(|scope| {
            let shared_handle = &shared;
            scope.spawn(move || {
                thread::sleep(Duration::from_millis(15));
                shared_handle.record(Key::KEY_SPACE, false);
            });
            let waited =
                shared.wait_until_released(&[Key::KEY_SPACE], Duration::from_millis(500));
            assert!(
                waited < Duration::from_millis(500),
                "release must end the wait before timeout: {waited:?}"
            );
        });
        assert!(!shared.is_held(Key::KEY_SPACE));
    }

    // --- Wave A3: metadata-only watcher primary selection + pure relayout ---

    #[test]
    fn doubleshift_selection_route_matrix() {
        use super::doubleshift_selection_route as route;
        use super::DoubleShiftSelectionRoute::{
            FallbackSelection, GestureSelection, WatcherSelection, Word,
        };

        let now = Instant::now();
        let fresh_offer = now - Duration::from_millis(100);
        let stale_offer = now - (SELECTION_FRESHNESS_WINDOW + Duration::from_secs(1));

        // Флаг выключен — всегда слово, независимо от watcher/жеста.
        assert_eq!(
            route(true, Some(true), true, None, Some(fresh_offer), now, false, false),
            Word
        );
        assert_eq!(
            route(false, Some(true), true, None, Some(fresh_offer), now, false, false),
            Word
        );

        // Watcher активен, primary присутствует, свежий offer, токена нет,
        // выделение не израсходовано — WatcherSelection без требования
        // свежего жеста (свежий offer сам по себе авторитетен).
        assert_eq!(
            route(false, Some(true), false, None, Some(fresh_offer), now, false, true),
            WatcherSelection
        );
        assert_eq!(
            route(false, Some(true), true, None, Some(fresh_offer), now, false, true),
            WatcherSelection
        );

        // Свежий offer старше/равен маркеру жеста — WatcherSelection; offer
        // раньше жеста (например Ctrl+A после старого primary) — не Watcher.
        assert_eq!(
            route(
                false,
                Some(true),
                true,
                Some(now - Duration::from_millis(300)),
                Some(fresh_offer),
                now,
                false,
                true,
            ),
            WatcherSelection
        );
        assert_eq!(
            route(
                false,
                Some(true),
                true,
                Some(now - Duration::from_millis(50)),
                Some(fresh_offer),
                now,
                false,
                true,
            ),
            FallbackSelection
        );

        // Stale offer (старше TTL 5 с) никогда не WatcherSelection: без
        // свежего жеста — Word, со свежим жестом — FallbackSelection.
        assert_eq!(
            route(false, Some(true), false, None, Some(stale_offer), now, false, true),
            Word
        );
        assert_eq!(
            route(false, Some(true), true, Some(now), Some(stale_offer), now, false, true),
            FallbackSelection
        );
        // Offer ровно на границе TTL считается несвежим.
        assert_eq!(
            route(
                false,
                Some(true),
                false,
                None,
                Some(now - SELECTION_FRESHNESS_WINDOW),
                now,
                false,
                true,
            ),
            Word
        );

        // Нет offer'а (Ctrl+A в Firefox после initial/reconnect) — свежий
        // жест идёт в FallbackSelection, никогда не в чтение старого primary.
        assert_eq!(
            route(false, Some(true), true, Some(now), None, now, false, true),
            FallbackSelection
        );
        assert_eq!(
            route(false, Some(true), false, None, None, now, false, true),
            Word
        );

        // Приоритет активного слова: непустой токен/completed_word идёт
        // word-путём даже при свежем primary offer/жесте.
        assert_eq!(
            route(true, Some(true), true, None, Some(fresh_offer), now, false, true),
            Word
        );
        assert_eq!(
            route(true, Some(true), false, None, Some(fresh_offer), now, false, true),
            Word
        );

        // One-shot: израсходованное выделение не переигрывается до нового
        // выделения/жеста/offer'а (в т.ч. не уходит в fallback).
        assert_eq!(
            route(false, Some(true), true, None, Some(fresh_offer), now, true, true),
            Word
        );
        assert_eq!(
            route(false, Some(true), true, Some(now), None, now, true, true),
            Word
        );

        // Watcher авторитетен и при отсутствии primary.
        assert_eq!(
            route(false, Some(false), true, None, Some(fresh_offer), now, false, true),
            Word
        );

        // Watcher недоступен (None) — прежний gesture-гейт свежести (жест
        // выделения приоритетнее токена, как в X5-пинах), но consumed делает
        // его one-shot.
        assert_eq!(
            route(false, None, true, None, None, now, false, true),
            GestureSelection
        );
        assert_eq!(
            route(true, None, true, None, None, now, false, true),
            GestureSelection
        );
        assert_eq!(
            route(false, None, true, None, None, now, true, true),
            Word
        );
        assert_eq!(
            route(true, None, false, None, None, now, false, true),
            Word
        );
        assert_eq!(
            route(false, None, false, None, None, now, false, true),
            Word
        );
    }

    #[test]
    fn watcher_primary_change_resets_stale_token_completed_and_pending() {
        use super::{CompletedWord, DeferredReplacement, RecentAutoCorrection};

        let mut state = RuntimeState::new(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.completed_word = Some(CompletedWord {
            on_screen: "привет".to_string(),
            token_layout: Layout::Ru,
            boundary: Some(' '),
        });
        state.pending_replacement = Some(DeferredReplacement {
            original_token: "ghbdtn".to_string(),
            boundary: ' ',
            word: "привет".to_string(),
            replacement: "привет ".to_string(),
            target_layout: Layout::Ru,
            timings: test_timings(),
            decision: myswitcher_core::Decision::keep(
                myswitcher_core::DecisionReason::AlreadyBestCandidate,
                "test",
            ),
            retries: 0,
        });
        state.mouse_drag_end = Some(Instant::now());
        state.recent_auto_correction = Some(RecentAutoCorrection {
            typed_token: "ghbdtn".to_string(),
            decision: myswitcher_core::Decision::keep(
                myswitcher_core::DecisionReason::AlreadyBestCandidate,
                "test",
            ),
            at: Instant::now(),
        });

        state.note_primary_selection_changed(Some(true), false);

        assert_eq!(state.primary_selection_present, Some(true));
        assert!(
            state.token.is_empty(),
            "new primary selection must clear the stale typed token"
        );
        assert!(state.completed_word.is_none());
        assert!(state.pending_replacement.is_none());
        assert!(state.mouse_drag_end.is_none());
        assert!(state.recent_auto_correction.is_none());

        // Повторный present=true (новый offer при уже present primary:
        // tap-and-drag/чужое приложение) тоже обязан сбросить устаревший
        // токен, даже если состояние watcher'а уже Some(true).
        state.token = "ghbdtn".to_string();
        state.mouse_drag_end = Some(Instant::now());
        state.note_primary_selection_changed(Some(true), false);
        assert!(state.token.is_empty());
        assert!(state.mouse_drag_end.is_none());

        // Потеря watcher'а возвращает None -> в маршруте снова работает
        // gesture-fallback.
        state.note_primary_selection_changed(None, false);
        assert_eq!(state.primary_selection_present, None);
        assert_eq!(
            super::doubleshift_selection_route(
                false,
                state.primary_selection_present,
                true,
                None,
                None,
                Instant::now(),
                false,
                true,
            ),
            super::DoubleShiftSelectionRoute::GestureSelection
        );
    }

    #[test]
    fn watcher_initial_and_debounce_control_selection_rearm() {
        let mut state = RuntimeState::new(Layout::EnUs);
        state.primary_selection_present = Some(true);
        state.selection_consumed = true;
        state.selection_consumed_at = Some(Instant::now() - Duration::from_millis(300));
        state.token = "ghbdtn".to_string();

        // initial=true (re)connect: только state sync, consumed не сбрасывает
        // и активный токен не трогает.
        state.note_primary_selection_changed(Some(true), true);
        assert!(state.selection_consumed, "initial event must not rearm selection");
        assert_eq!(state.token, "ghbdtn", "initial event must not clear active token");

        // Обычный новый offer после debounce снова взводит selection и
        // очищает stale-токен.
        state.note_primary_selection_changed(Some(true), false);
        assert!(!state.selection_consumed);
        assert!(state.token.is_empty());

        // Сразу после конвертации новый offer (в пределах 250 мс) не
        // взводит selection повторно.
        state.mark_selection_consumed(Instant::now());
        state.note_primary_selection_changed(Some(true), false);
        assert!(
            state.selection_consumed,
            "new offer within the 250 ms debounce must not rearm selection"
        );

        // После debounce — взводит.
        state.selection_consumed_at = Some(Instant::now() - Duration::from_millis(300));
        state.note_primary_selection_changed(Some(true), false);
        assert!(!state.selection_consumed);
    }

    #[test]
    fn new_selection_gesture_rearms_consumed_selection() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        state.mark_selection_consumed(Instant::now());
        mouse_drag(&app, &mut controller, &mut injector, &mut state);
        assert!(
            !state.selection_consumed,
            "new mouse drag selection must rearm consumed selection"
        );

        state.mark_selection_consumed(Instant::now());
        state.token = "ghbdtn".to_string();
        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_RIGHT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTSHIFT,
            },
        ] {
            handle_event(app.clone(), &mut controller, &mut injector, &mut state, event)
                .expect("keyboard selection event must be handled");
        }
        assert!(
            !state.selection_consumed,
            "new keyboard selection must rearm consumed selection"
        );
        assert!(
            state.token.is_empty(),
            "keyboard selection extension clears stale typed token"
        );
    }

    #[test]
    fn watcher_selection_event_does_not_touch_press_counters_or_pending_batches() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let queue = EventQueue::new(sender);
        assert!(queue.send_primary_selection_changed(Some(true), false));
        assert_eq!(queue.pending_batches.load(Ordering::Acquire), 0);
        assert_eq!(queue.physical_press_counter.load(Ordering::Acquire), 0);
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(super::ReaderMessage::PrimarySelectionChanged { present, initial }) => {
                assert_eq!(present, Some(true));
                assert!(!initial);
            }
            _ => panic!("expected PrimarySelectionChanged message"),
        }
        assert_eq!(
            queue.pending_batches.load(Ordering::Acquire),
            0,
            "watcher event must not reserve a pending input batch"
        );
    }

    #[test]
    fn doubleshift_with_watcher_prefers_typed_token_over_primary() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.primary_selection_present = Some(true);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("primary selection must not be read while a typed token exists")
        };
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn doubleshift_with_watcher_fresh_offer_reads_primary_without_fresh_gesture() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        digits_route_hits_reset();
        state.doubleshift_selection_reader = selection_reader_digits_counting;
        // Реальный non-initial offer даёт свежесть; свежего drag-маркера нет.
        state.note_primary_selection_changed(Some(true), false);
        state.mouse_drag_end = None;
        state.last_keyboard_press = Some(Instant::now());
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert_eq!(
            digits_route_hits(),
            1,
            "fresh watcher offer must authorize reading primary without a gesture"
        );
        assert!(log.snapshot().is_empty());
        assert!(state.token.is_empty());
        assert!(
            state.selection_consumed,
            "attempted selection conversion must consume the current selection"
        );

        // Второй DoubleShift без нового выделения — no-op (Caramba): primary
        // повторно не читается, дубля текста нет.
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            digits_route_hits(),
            1,
            "consumed selection must not be re-read on the second DoubleShift"
        );
        assert!(log.snapshot().is_empty());

        // Новый primary offer после debounce снова взводит selection.
        state.selection_consumed_at = Some(Instant::now() - Duration::from_millis(300));
        state.note_primary_selection_changed(Some(true), false);
        assert!(!state.selection_consumed);
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            digits_route_hits(),
            2,
            "new selection after debounce must allow selection conversion again"
        );
    }

    #[test]
    fn doubleshift_with_watcher_absent_primary_ignores_stale_gesture_marker() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let mut state = RuntimeState::new(Layout::EnUs);
        state.primary_selection_present = Some(false);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("watcher says there is no primary selection; reader must not be called")
        };
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        type_ghbdtn(&app, &mut controller, &mut injector, &mut state);
        // Даже старый/свежий gesture-маркер не перебивает авторитетный
        // watcher: primary отсутствует — идём word-путём.
        state.mouse_drag_end = Some(Instant::now());
        state.last_keyboard_press = None;
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<_>>());
    }

    #[test]
    fn selection_pure_strategy_pastes_strict_key_table_relayout_without_learning() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");

        super::convert_prepared_selection(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            "ghbdtn.",
            crate::selected_text::SelectionConversionStrategy::PureRelayout,
            &crate::selected_text::NoopPrimarySelectionStore,
            true,
            &clipboard,
        )
        .expect("pure selection conversion must succeed on the fake clipboard");

        let events = log.snapshot();
        assert_eq!(
            events.first(),
            Some(&RecordedEvent::StageClipboard("приветю".to_string())),
            "strict key-table pure relayout must remap trailing dot to ю"
        );
        assert!(events.contains(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(
            events.last(),
            Some(&RecordedEvent::RestoreClipboard(Some(
                "старый текст".to_string()
            )))
        );
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert_eq!(app.lock().stats.selected_text_conversions, 1);
        assert!(
            app.lock().engine.learning.entries.is_empty(),
            "[ManualRequest, LayoutMapped] pure relayout must not feed learning"
        );
        assert!(
            app.lock().engine.tiny_assistant.feedback.is_empty(),
            "pure relayout must not feed tiny-model feedback"
        );
    }

    #[test]
    fn selection_pure_handles_uppercase_digits_and_symbols() {
        for (input, expected, target) in [
            ("GHBDTN 123!", "ПРИВЕТ 123!", Layout::Ru),
            ("ПРИВЕТ 42?", "GHBDTN 42?", Layout::EnUs),
        ] {
            let temp = tempfile::tempdir().expect("failed to create temp dir");
            let app = replace_daemon_app(loose_timings_config(), temp.path());
            let mut state = RuntimeState::new(Layout::EnUs);
            let log = EventLog::default();
            let (mut injector, mut controller) = recording_rig(log.clone());
            let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");
            super::convert_prepared_selection(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                input,
                crate::selected_text::SelectionConversionStrategy::PureRelayout,
                &crate::selected_text::NoopPrimarySelectionStore,
                true,
                &clipboard,
            )
            .expect("pure selection conversion must succeed");
            let events = log.snapshot();
            assert_eq!(
                events.first(),
                Some(&RecordedEvent::StageClipboard(expected.to_string())),
                "pure relayout must preserve uppercase/digits/symbols for {input:?}"
            );
            assert!(
                events.contains(&RecordedEvent::SwitchTo(target.clone())),
                "target layout for {input:?} must be {target:?}: {events:?}"
            );
        }
    }

    #[test]
    fn info_trace_logs_never_include_word_or_replacement_text() {
        let ((), logs) = with_info_capture(|| {
            let log = EventLog::default();
            let (mut injector, mut controller) = recording_rig(log.clone());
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
                physical_held_keys: None,
            })
            .expect("replace_last_token success for privacy trace test");

            let clipboard = FakePasteClipboard::available(log.clone(), "старый текст");
            let selection_suppressor = InjectionSuppressor::new();
            crate::replacement::replace_selected_text_with_strategy(
                &mut injector,
                &mut controller,
                "пробую",
                Layout::Ru,
                false,
                &selection_suppressor,
                test_timings(),
                &counter,
                counter.load(Ordering::Acquire),
                &clipboard,
                crate::selected_text::SelectionConversionStrategy::PureRelayout,
            )
            .expect("selection replace success for privacy trace test");
        });

        assert!(logs.contains("replacement applied"), "{logs}");
        assert!(
            logs.contains("selected text replacement finished"),
            "{logs}"
        );
        assert!(logs.contains("strategy=\"pure\"") || logs.contains("strategy=pure"));
        assert!(logs.contains("original_len=6"), "{logs}");
        assert!(logs.contains("replacement_len=6"), "{logs}");
        for secret in ["ghbdtn", "привет", "пробую", "старый текст"] {
            assert!(
                !logs.contains(secret),
                "INFO trace must not contain user text {secret:?}: {logs}"
            );
        }
    }

    // --- L3: stale-primary / guarded Ctrl+C fallback -------------------------

    fn fallback_context(kind: FieldKind) -> ActiveWindowContext {
        ActiveWindowContext {
            app_name: Some("test-app".to_string()),
            window_class: Some("TestWindow".to_string()),
            field_kind: kind,
            title: None,
        }
    }

    struct FakeFallbackClipboard {
        reads: Vec<ClipboardResult<String>>,
        writes: Vec<String>,
        fail_writes: bool,
    }

    impl FakeFallbackClipboard {
        fn new(reads: Vec<ClipboardResult<String>>) -> Self {
            Self {
                reads,
                writes: Vec::new(),
                fail_writes: false,
            }
        }

        fn failing_writes(reads: Vec<ClipboardResult<String>>) -> Self {
            Self {
                reads,
                writes: Vec::new(),
                fail_writes: true,
            }
        }
    }

    impl super::SelectionFallbackClipboard for FakeFallbackClipboard {
        fn read_clipboard(&mut self) -> ClipboardResult<String> {
            if self.reads.is_empty() {
                panic!("unexpected CLIPBOARD read");
            }
            self.reads.remove(0)
        }

        fn write_clipboard(&mut self, text: &str) -> ClipboardResult<()> {
            self.writes.push(text.to_string());
            if self.fail_writes {
                Err(ClipboardError::Timeout)
            } else {
                Ok(())
            }
        }
    }

    struct RecordingFallbackPasteClipboard {
        staged: std::cell::RefCell<Vec<String>>,
        restored: std::cell::RefCell<Vec<(Option<String>, String)>>,
    }

    impl RecordingFallbackPasteClipboard {
        fn new() -> Self {
            Self {
                staged: std::cell::RefCell::new(Vec::new()),
                restored: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl crate::selected_text::PasteClipboard for RecordingFallbackPasteClipboard {
        fn stage(&self, replacement: &str) -> ClipboardResult<Option<String>> {
            self.staged.borrow_mut().push(replacement.to_string());
            // Намеренно возвращаем захваченный текст как мнимый «saved»:
            // адаптер fallback обязан подменить его исходным backup.
            Ok(Some("captured clipboard".to_string()))
        }

        fn restore(&self, saved: Option<String>, our_replacement: &str) {
            self.restored
                .borrow_mut()
                .push((saved, our_replacement.to_string()));
        }
    }

    #[test]
    fn watcher_initial_and_reconnect_do_not_mark_offer_fresh_or_rearm() {
        let now = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);
        state.note_primary_selection_changed(Some(true), false);
        assert!(
            state.last_primary_offer_at.is_some(),
            "real non-initial primary offer must store freshness timestamp"
        );

        state.mark_selection_consumed(now);
        state.token = "ghbdtn".to_string();
        state.mouse_drag_end = Some(now);
        state.note_primary_selection_changed(Some(true), true);

        assert_eq!(
            state.last_primary_offer_at, None,
            "initial/reconnect event must not mark primary offer fresh"
        );
        assert!(
            state.selection_consumed,
            "initial/reconnect event must not rearm selection"
        );
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.mouse_drag_end, Some(now));
        assert_eq!(
            super::doubleshift_selection_route(
                false,
                state.primary_selection_present,
                false,
                state.mouse_drag_end,
                state.last_primary_offer_at,
                now,
                false,
                true,
            ),
            super::DoubleShiftSelectionRoute::Word,
            "watcher present without a real fresh offer must not read primary"
        );
    }

    #[test]
    fn plain_mouse_press_consumes_selection_and_plain_click_does_not_rearm() {
        let now = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);
        state.primary_selection_present = Some(true);
        state.last_primary_offer_at = Some(now);
        state.selection_consumed = false;
        state.token = "ghbdtn".to_string();

        assert!(super::handle_mouse_event(
            &mut state,
            &PlatformInputEvent::MousePress {
                button: MouseButton::Left,
            },
        ));
        assert!(
            state.selection_consumed,
            "plain mouse press must consume/invalidate the selection"
        );
        assert!(state.token.is_empty());
        assert!(state.mouse_drag_end.is_none());

        assert!(super::handle_mouse_event(
            &mut state,
            &PlatformInputEvent::MouseRelease {
                button: MouseButton::Left,
            },
        ));
        assert!(
            state.selection_consumed,
            "plain click release is not a selection gesture and must not rearm"
        );
        assert!(state.mouse_drag_end.is_none());
        assert_eq!(
            super::doubleshift_selection_route(
                false,
                state.primary_selection_present,
                false,
                state.mouse_drag_end,
                state.last_primary_offer_at,
                now,
                state.selection_consumed,
                true,
            ),
            super::DoubleShiftSelectionRoute::Word
        );
    }

    #[test]
    fn ordinary_typing_consumes_selection_until_new_gesture_or_offer() {
        let now = Instant::now();
        let mut state = RuntimeState::new(Layout::EnUs);
        state.primary_selection_present = Some(true);
        state.last_primary_offer_at = Some(now);
        state.selection_consumed = false;

        state.note_keyboard_press(now);
        assert!(
            state.selection_consumed,
            "ordinary non-modifier typing must consume/invalidate selection"
        );
        assert_eq!(state.selection_consumed_at, Some(now));
        assert_eq!(
            super::doubleshift_selection_route(
                false,
                state.primary_selection_present,
                false,
                None,
                state.last_primary_offer_at,
                now,
                state.selection_consumed,
                true,
            ),
            super::DoubleShiftSelectionRoute::Word
        );

        // Новый жест выделения взводит selection заново.
        state.note_mouse_drag_end(now);
        assert!(!state.selection_consumed);
        assert_eq!(state.mouse_drag_end, Some(now));

        // Новый свежий primary offer после debounce тоже взводит.
        state.mark_selection_consumed(now);
        state.selection_consumed_at = Some(now - Duration::from_millis(300));
        state.note_primary_selection_changed(Some(true), false);
        assert!(!state.selection_consumed);
    }

    #[test]
    fn focus_change_consumes_selection_and_new_gesture_or_offer_rearms() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = focus_test_app(temp.path());
        let flag = Arc::new(AtomicBool::new(false));
        let mut state = focus_test_state(flag);
        let now = Instant::now();
        state.primary_selection_present = Some(true);
        state.last_primary_offer_at = Some(now);
        state.selection_consumed = false;
        state.mouse_drag_end = Some(now);
        let mut controller = RecordingLayoutController::new(EventLog::default());

        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("consume_focus_change failed");

        assert!(
            state.selection_consumed,
            "focus change must consume/invalidate selection"
        );
        assert!(state.mouse_drag_end.is_none());
        assert!(state.token.is_empty());
        assert_eq!(
            super::doubleshift_selection_route(
                false,
                state.primary_selection_present,
                false,
                state.mouse_drag_end,
                state.last_primary_offer_at,
                Instant::now(),
                state.selection_consumed,
                true,
            ),
            super::DoubleShiftSelectionRoute::Word
        );

        state.note_mouse_drag_end(Instant::now());
        assert!(
            !state.selection_consumed,
            "new selection gesture must rearm after focus change"
        );

        state.mark_selection_consumed(Instant::now());
        state.selection_consumed_at = Some(Instant::now() - Duration::from_millis(300));
        state.note_primary_selection_changed(Some(true), false);
        assert!(
            !state.selection_consumed,
            "fresh primary offer after debounce must rearm after focus change"
        );
    }

    #[test]
    fn log_scenario_word_doubleshift_does_not_consume_selection_and_late_gesture_never_reads_stale_primary(
    ) {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("stale primary selection must never be read in the live-bug scenario")
        };
        state.primary_selection_present = Some(true);
        // Мышиный жест в T: primary offer свежий (T+3s < TTL 5s), маркер T.
        let gesture_at = Instant::now() - Duration::from_secs(3);
        state.last_primary_offer_at = Some(gesture_at);
        state.mouse_drag_end = Some(gesture_at);
        state.last_keyboard_press = None;
        state.selection_consumed = false;
        state.token = "ghbdtn".to_string();
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        // Word-path DoubleShift в T+3s: активный токен имеет приоритет и не
        // расходует выделение.
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "привет");
        assert!(
            !state.selection_consumed,
            "word-path DoubleShift must not consume the selection marker"
        );
        assert_eq!(
            state.mouse_drag_end,
            Some(gesture_at),
            "word-path DoubleShift must not spend the gesture marker"
        );
        assert_eq!(app.lock().stats.selected_text_conversions, 0);

        // Спустя 4.5 минуты пустой токен: offer и жест давно stale. Поздний
        // DoubleShift не должен читать старый primary (reader паникует) и
        // не должен ничего конвертировать.
        let stale_at = Instant::now() - Duration::from_secs(270);
        state.last_primary_offer_at = Some(stale_at);
        state.mouse_drag_end = Some(stale_at);
        state.last_keyboard_press = Some(stale_at);
        state.token.clear();
        state.completed_word = None;
        let events_before = log.snapshot().len();
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(
            log.snapshot().len(),
            events_before,
            "late empty-token DoubleShift must be a no-op, not stale-primary conversion"
        );
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn ctrl_a_with_watcher_old_offer_routes_to_fallback_and_never_reads_primary() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.doubleshift_selection_reader = || -> ClipboardResult<Option<String>> {
            panic!("Ctrl+A in Firefox must never read stale primary selection")
        };
        state.primary_selection_present = Some(true);
        // Старый primary offer ещё в пределах TTL, но раньше жеста Ctrl+A.
        state.last_primary_offer_at = Some(Instant::now() - Duration::from_secs(1));
        state.selection_consumed = false;
        state.token = "ghbdtn".to_string();
        // Hermetic guard: окно отсутствует -> безопасный no-op без Ctrl+C и
        // без обращения к live CLIPBOARD.
        state.fallback_window_override = Some(None);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTCTRL,
            },
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease { key: Key::KEY_A },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_LEFTCTRL,
            },
        ] {
            send_test_event(&app, &mut controller, &mut injector, &mut state, event);
        }
        assert!(state.mouse_drag_end.is_some());
        assert!(
            !state.selection_consumed,
            "Ctrl+A selection gesture must rearm selection before resolving"
        );
        let offer_at = state.last_primary_offer_at.expect("offer timestamp kept");
        assert!(
            state.mouse_drag_end.expect("fresh gesture marker") > offer_at,
            "Ctrl+A marker is newer than old primary offer"
        );

        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);

        assert!(
            log.snapshot().is_empty(),
            "fallback route with no window must not inject Ctrl+C or convert"
        );
        assert!(
            state.selection_consumed,
            "fallback attempt must consume selection to prevent repeat spins"
        );
        assert!(state.token.is_empty());
        assert!(state.mouse_drag_end.is_none());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn ctrl_c_fallback_guard_allows_only_safe_field_kinds() {
        assert!(super::ctrl_c_fallback_field_kind_allowed(FieldKind::Normal));
        assert!(super::ctrl_c_fallback_field_kind_allowed(FieldKind::Search));
        assert!(super::ctrl_c_fallback_field_kind_allowed(
            FieldKind::CodeEditor
        ));
        assert!(!super::ctrl_c_fallback_field_kind_allowed(
            FieldKind::Terminal
        ));
        assert!(!super::ctrl_c_fallback_field_kind_allowed(
            FieldKind::Password
        ));
        assert!(!super::ctrl_c_fallback_field_kind_allowed(
            FieldKind::Unknown
        ));
        assert!(!super::ctrl_c_fallback_allowed(None));

        for kind in [
            FieldKind::Normal,
            FieldKind::Search,
            FieldKind::CodeEditor,
        ] {
            let context = fallback_context(kind);
            assert!(super::ctrl_c_fallback_allowed(Some(&context)));
        }
        for kind in [
            FieldKind::Terminal,
            FieldKind::Password,
            FieldKind::Unknown,
        ] {
            let context = fallback_context(kind);
            assert!(!super::ctrl_c_fallback_allowed(Some(&context)));
        }
    }

    #[test]
    fn ctrl_c_fallback_refuses_terminal_password_unknown_and_missing_window() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());

        let windows = vec![
            None,
            Some(fallback_context(FieldKind::Terminal)),
            Some(fallback_context(FieldKind::Password)),
            Some(fallback_context(FieldKind::Unknown)),
        ];
        for window in windows {
            let mut state = RuntimeState::new(Layout::EnUs);
            state.token = "ghbdtn".to_string();
            state.selection_consumed = false;
            state.mouse_drag_end = Some(Instant::now());
            let log = EventLog::default();
            let (mut injector, mut controller) = recording_rig(log.clone());
            let mut clipboard = FakeFallbackClipboard::new(Vec::new());
            let clipboard_dyn: &mut dyn super::SelectionFallbackClipboard = &mut clipboard;

            super::run_ctrl_c_selection_fallback_inner(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                window.as_ref(),
                Some(clipboard_dyn),
                &crate::selected_text::PlatformPasteClipboard,
                Duration::ZERO,
                true,
            )
            .expect("refused fallback must be a safe no-op");

            assert!(
                log.snapshot().is_empty(),
                "protected/unknown/missing window must never receive Ctrl+C"
            );
            assert!(clipboard.reads.is_empty(), "clipboard must not be touched");
            assert!(clipboard.writes.is_empty());
            assert!(state.selection_consumed);
            assert!(state.token.is_empty());
            assert!(state.mouse_drag_end.is_none());
            assert_eq!(app.lock().stats.selected_text_conversions, 0);
        }
    }

    #[test]
    fn ctrl_c_fallback_unchanged_clipboard_self_check_is_safe_noop() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.selection_consumed = false;
        state.mouse_drag_end = Some(Instant::now());
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let mut clipboard = FakeFallbackClipboard::new(vec![
            Ok("same clipboard".to_string()),
            Ok("same clipboard".to_string()),
        ]);
        let clipboard_dyn: &mut dyn super::SelectionFallbackClipboard = &mut clipboard;
        let window = fallback_context(FieldKind::Normal);

        super::run_ctrl_c_selection_fallback_inner(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Some(&window),
            Some(clipboard_dyn),
            &crate::selected_text::PlatformPasteClipboard,
            Duration::ZERO,
            true,
        )
        .expect("unchanged clipboard self-check must be a safe no-op");

        assert_eq!(
            log.snapshot(),
            vec![
                RecordedEvent::EmitKeyPress(Key::KEY_LEFTCTRL.code()),
                RecordedEvent::EmitKeyPress(Key::KEY_C.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_C.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_LEFTCTRL.code()),
            ],
            "only Ctrl+C is injected; no conversion/switch follows"
        );
        assert!(
            clipboard.writes.is_empty(),
            "unchanged backup needs no restore write"
        );
        assert!(state.selection_consumed);
        assert!(state.token.is_empty());
        assert!(state.mouse_drag_end.is_none());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
        assert_eq!(app.lock().stats.corrected_words, 0);
    }

    #[test]
    fn ctrl_c_fallback_empty_or_failed_capture_restores_backup_and_noops() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let cases = vec![
            vec![Ok("old clipboard".to_string()), Ok(String::new())],
            vec![
                Ok("old clipboard".to_string()),
                Err(ClipboardError::Timeout),
            ],
        ];
        for reads in cases {
            let mut state = RuntimeState::new(Layout::EnUs);
            state.token = "ghbdtn".to_string();
            state.selection_consumed = false;
            state.mouse_drag_end = Some(Instant::now());
            let log = EventLog::default();
            let (mut injector, mut controller) = recording_rig(log.clone());
            let mut clipboard = FakeFallbackClipboard::new(reads);
            let clipboard_dyn: &mut dyn super::SelectionFallbackClipboard = &mut clipboard;
            let window = fallback_context(FieldKind::Normal);

            super::run_ctrl_c_selection_fallback_inner(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                Some(&window),
                Some(clipboard_dyn),
                &crate::selected_text::PlatformPasteClipboard,
                Duration::ZERO,
                true,
            )
            .expect("empty/failed capture must be a safe no-op");

            assert_eq!(clipboard.writes, vec!["old clipboard".to_string()]);
            assert!(
                !log.snapshot()
                    .iter()
                    .any(|event| matches!(event, RecordedEvent::SwitchTo(_))),
                "empty/failed capture must not convert last word or stale buffer"
            );
            assert!(state.selection_consumed);
            assert!(state.token.is_empty());
            assert_eq!(app.lock().stats.selected_text_conversions, 0);
        }
    }

    #[test]
    fn ctrl_c_fallback_new_clipboard_text_restores_backup_then_converts_capture() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.selection_consumed = false;
        state.mouse_drag_end = Some(Instant::now());
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let mut clipboard = FakeFallbackClipboard::new(vec![
            Ok("old clipboard".to_string()),
            Ok("1234".to_string()),
        ]);
        let clipboard_dyn: &mut dyn super::SelectionFallbackClipboard = &mut clipboard;
        let window = fallback_context(FieldKind::Normal);

        super::run_ctrl_c_selection_fallback_inner(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Some(&window),
            Some(clipboard_dyn),
            &crate::selected_text::PlatformPasteClipboard,
            Duration::ZERO,
            true,
        )
        .expect("new clipboard capture must convert through the selection path");

        assert_eq!(
            clipboard.writes,
            vec!["old clipboard".to_string()],
            "ordinary clipboard backup must be restored before conversion"
        );
        assert_eq!(
            log.snapshot(),
            vec![
                RecordedEvent::EmitKeyPress(Key::KEY_LEFTCTRL.code()),
                RecordedEvent::EmitKeyPress(Key::KEY_C.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_C.code()),
                RecordedEvent::EmitKeyRelease(Key::KEY_LEFTCTRL.code()),
            ],
            "captured identity text converts without switching/injecting"
        );
        assert!(state.selection_consumed);
        assert!(state.token.is_empty());
        assert!(state.mouse_drag_end.is_none());
        assert_eq!(app.lock().stats.selected_text_conversions, 0);
    }

    #[test]
    fn ctrl_c_fallback_preserves_original_backup_when_pre_restore_fails() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(loose_timings_config(), temp.path());
        let mut state = RuntimeState::new(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.selection_consumed = false;
        state.mouse_drag_end = Some(Instant::now());
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let mut clipboard = FakeFallbackClipboard::failing_writes(vec![
            Ok("U".to_string()),
            Ok("ghbdtn.".to_string()),
        ]);
        let clipboard_dyn: &mut dyn super::SelectionFallbackClipboard = &mut clipboard;
        let paste = RecordingFallbackPasteClipboard::new();
        let window = fallback_context(FieldKind::Normal);

        super::run_ctrl_c_selection_fallback_inner(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            Some(&window),
            Some(clipboard_dyn),
            &paste,
            Duration::ZERO,
            true,
        )
        .expect("fallback must not depend on a pre-restore write before staging");

        assert!(
            clipboard.writes.is_empty(),
            "redundant pre-restore write must be gone: {:?}",
            clipboard.writes
        );
        assert_eq!(
            paste.staged.borrow().as_slice(),
            &["приветю".to_string()],
            "captured text must be staged through the paste path"
        );
        assert_eq!(
            paste.restored.borrow().as_slice(),
            &[(Some("U".to_string()), "приветю".to_string())],
            "restore must return the original backup U, not the captured clipboard text"
        );
        assert_eq!(app.lock().stats.selected_text_conversions, 1);
    }

    // --- T5b: mid-word grab-mode revisions (shadow-first) ---

    fn midword_test_config(enabled: bool, shadow: bool) -> AppConfig {
        let mut config = loose_timings_config();
        config.features.midword_enabled = enabled;
        config.features.midword_shadow = shadow;
        config.engine.timings.layout_activation_to_backspaces_ms = 1;
        config.engine.timings.backspaces_to_retyping_ms = 1;
        config.engine.timings.per_char_delay_ms = 1;
        config.engine.timings.layout_switch_verify_timeout_ms = 50;
        config.engine.timings.layout_switch_num_retries = 1;
        config.engine.timings.layout_switch_retry_delay_ms = 1;
        config
    }

    fn grab_runtime_state(initial_layout: Layout) -> RuntimeState {
        let mut state = RuntimeState::new(initial_layout);
        state.passive_capture = false;
        state
    }

    fn midword_press_event() -> PlatformInputEvent {
        PlatformInputEvent::KeyPress { key: Key::KEY_N }
    }

    fn capture_info_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        with_info_capture(f)
    }

    #[test]
    fn midword_hook_respects_field_exclusions_and_auto_switch() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for kind in [FieldKind::Terminal, FieldKind::CodeEditor, FieldKind::Password] {
            state.token_window = Some(ActiveWindowContext {
                window_class: Some("konsole".to_string()),
                app_name: Some("org.kde.konsole".to_string()),
                field_kind: kind,
                title: None,
            });
            super::maybe_run_midword_revision(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                midword_press_event(),
            )
            .expect("blocked midword context must be a no-op");
            assert_eq!(
                state.midword_guard.generation(),
                0,
                "{kind:?} must not open a midword generation"
            );
            assert_eq!(state.token, "ghbdtn");
            assert_eq!(state.token_layout, Layout::EnUs);
            assert_eq!(app.lock().active_layout, Layout::EnUs);
            assert!(
                log.snapshot().is_empty(),
                "{kind:?} must not emit or switch layout: {:?}",
                log.snapshot()
            );
        }

        // Normal field, but app is on the exception list.
        state.token_window = Some(ActiveWindowContext {
            window_class: Some("code".to_string()),
            app_name: Some("code".to_string()),
            field_kind: FieldKind::Normal,
            title: None,
        });
        app.lock()
            .engine
            .exceptions
            .apps
            .push("code".to_string());
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("excluded app must be a no-op");
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(log.snapshot().is_empty());

        // Normal field, app allowed, but auto-switch is disabled.
        app.lock().engine.exceptions.apps.clear();
        state.token_window = Some(ActiveWindowContext {
            window_class: Some("firefox".to_string()),
            app_name: Some("firefox".to_string()),
            field_kind: FieldKind::Normal,
            title: None,
        });
        app.lock().auto_switch = false;
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("auto-switch off must be a no-op");
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(log.snapshot().is_empty());

        // Sanity: with auto-switch on and a safe field the same state revises.
        app.lock().auto_switch = true;
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("safe normal field must allow midword");
        assert_eq!(state.midword_guard.generation(), 1);
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
    }

    #[test]
    fn midword_hook_inactive_for_default_and_passive() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(AppConfig::default(), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("inactive midword hook must be a no-op");
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(log.snapshot().is_empty());

        let temp2 = tempfile::tempdir().expect("failed to create temp dir");
        let app2 = replace_daemon_app(midword_test_config(true, false), temp2.path());
        let mut state2 = grab_runtime_state(Layout::EnUs);
        state2.passive_capture = true;
        state2.token = "ghbdtn".to_string();
        state2.token_layout = Layout::EnUs;
        let log2 = EventLog::default();
        let (mut injector2, mut controller2) = recording_rig(log2.clone());
        super::maybe_run_midword_revision(
            &app2,
            &mut controller2,
            &mut injector2,
            &mut state2,
            midword_press_event(),
        )
        .expect("passive midword hook must be a no-op");
        assert_eq!(state2.token, "ghbdtn");
        assert_eq!(state2.token_layout, Layout::EnUs);
        assert_eq!(state2.midword_guard.generation(), 0);
        assert!(log2.snapshot().is_empty());
    }

    #[test]
    fn midword_shadow_logs_metadata_without_emission_or_mutation() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        // Both flags on: shadow must win over live emission.
        let app = replace_daemon_app(midword_test_config(true, true), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        state.completed_word = Some(super::CompletedWord {
            on_screen: "ghbdtn".to_string(),
            token_layout: Layout::EnUs,
            boundary: Some(' '),
        });
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        let (result, logs) = capture_info_logs(|| {
            super::maybe_run_midword_revision(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                midword_press_event(),
            )
        });
        result.expect("shadow hook must succeed");

        assert!(log.snapshot().is_empty(), "shadow must not emit or switch layout");
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(state.midword_guard.generation(), 1);
        assert!(state.midword_guard.can_attempt());
        assert!(state.completed_word.is_some(), "shadow must not touch completed_word");
        assert!(logs.contains("midword shadow candidate"), "{logs}");
        assert!(logs.contains("token_len=6"), "{logs}");
        assert!(logs.contains("mapped_len=6"), "{logs}");
        assert!(logs.contains("en_US"), "{logs}");
        assert!(logs.contains("ru_RU"), "{logs}");
        assert!(logs.contains("generation=1"), "{logs}");
        assert!(!logs.contains("ghbdtn"), "shadow log must not contain token text: {logs}");
        assert!(!logs.contains("привет"), "shadow log must not contain mapped text: {logs}");
    }

    #[test]
    fn midword_live_applied_rebases_and_next_press_allows_another_flip() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        state.completed_word = Some(super::CompletedWord {
            on_screen: "ghbdtn".to_string(),
            token_layout: Layout::EnUs,
            boundary: Some(' '),
        });
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("live midword hook must succeed");

        let events = log.snapshot();
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(count_backspace_clicks(&events), 6);
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<char>>());
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert!(state.completed_word.is_none());
        assert_eq!(state.midword_guard.generation(), 1);
        assert!(!state.midword_guard.can_attempt());
        assert_eq!(app.lock().stats.corrected_words, 0);
        assert!(app.lock().engine.learning.entries.is_empty());
        assert!(app.lock().engine.tiny_assistant.feedback.is_empty());

        // Same generation is consumed; next physical press opens a fresh
        // generation (still no candidate for the already-rebased token).
        let baseline = events.len();
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("next press must be handled");
        assert_eq!(state.midword_guard.generation(), 2);
        assert!(state.midword_guard.can_attempt());
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(log.snapshot().len(), baseline, "no second emission without candidate");

        // A fresh candidate on a later physical press can flip again (past
        // the injection suppression window of the first applied revision).
        state.suppressor = InjectionSuppressor::new();
        state.token = "vbh".to_string();
        state.token_layout = Layout::EnUs;
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("second candidate press must be handled");
        let after = log.snapshot();
        let tail = &after[baseline..];
        assert_eq!(tail.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(count_backspace_clicks(tail), 3);
        assert_eq!(emitted_chars(tail), "мир".chars().collect::<Vec<char>>());
        assert_eq!(state.token, "мир");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(state.midword_guard.generation(), 3);
        assert!(!state.midword_guard.can_attempt());
        assert_eq!(app.lock().stats.corrected_words, 0);
    }

    #[test]
    fn midword_non_applied_keeps_source_token_and_restores_layout() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let counter = Arc::new(AtomicU64::new(0));
        let mut state = RuntimeState::with_focus_tracking(
            Layout::EnUs,
            Arc::new(AtomicBool::new(false)),
            counter.clone(),
            Arc::new(HeldKeys::new()),
        );
        state.passive_capture = false;
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let mut injector = RecordingInjector::new(log.clone());
        let mut controller =
            RecordingLayoutController::race(log.clone(), counter.clone(), Layout::EnUs);

        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("raced midword hook must not fail");

        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(state.midword_guard.generation(), 1);
        assert!(!state.midword_guard.can_attempt());
        let events = log.snapshot();
        assert_eq!(count_layout_switches(&events), 2, "{events:?}");
        assert_eq!(events.first(), Some(&RecordedEvent::SwitchTo(Layout::Ru)));
        assert_eq!(events.last(), Some(&RecordedEvent::SwitchTo(Layout::EnUs)));
        assert_eq!(count_backspace_clicks(&events), 0);
        assert!(emitted_chars(&events).is_empty());
        assert_eq!(app.lock().stats.corrected_words, 0);
    }

    #[test]
    fn midword_guard_resets_on_focus_change_and_boundary_and_hook_noops_on_empty_token() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        state.midword_guard.on_physical_press();
        state.midword_guard.mark_attempt();
        assert!(!state.midword_guard.can_attempt());
        state.mark_focus_changed();
        consume_focus_change(&app, &mut controller, &mut state)
            .expect("focus change must be handled");
        assert!(state.token.is_empty());
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(state.midword_guard.can_attempt());
        assert!(state.completed_word.is_none());

        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        state.midword_guard.on_physical_press();
        state.midword_guard.mark_attempt();
        assert!(!state.midword_guard.can_attempt());
        let should_forward = handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_SPACE },
        )
        .expect("boundary must be handled");
        assert!(should_forward);
        assert!(state.token.is_empty(), "boundary must clear token");
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(state.midword_guard.can_attempt());

        let completed_before = state.completed_word.clone();
        let baseline = log.snapshot().len();
        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("empty-token hook must be a no-op");
        assert!(state.token.is_empty());
        assert_eq!(log.snapshot().len(), baseline, "empty token must not emit");
        assert_eq!(state.completed_word, completed_before);
        assert!(state.midword_guard.can_attempt());
    }

    #[test]
    fn midword_doubleshift_after_rebase_restores_source_token_and_layout() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            midword_press_event(),
        )
        .expect("midword rebase must succeed");
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().active_layout, Layout::Ru);

        // The gesture runs after the injection suppression window of the
        // applied mid-word revision.
        state.suppressor = InjectionSuppressor::new();
        let baseline = log.snapshot().len();
        double_shift_gesture(&app, &mut controller, &mut injector, &mut state);
        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        let events = log.snapshot();
        let tail = &events[baseline..];
        assert!(
            tail.iter().any(|event| matches!(event, RecordedEvent::SwitchTo(Layout::EnUs))),
            "rollback must switch back to source layout: {tail:?}"
        );
        assert_eq!(count_backspace_clicks(tail), 6);
        assert!(state.completed_word.is_none());

        // Next typed character extends the rolled-back word.
        handle_event(
            app.clone(),
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyPress { key: Key::KEY_A },
        )
        .expect("typing after rollback must be handled");
        assert_eq!(state.token, "ghbdtna");
        assert_eq!(state.token_layout, Layout::EnUs);
    }

    #[test]
    fn backend_loop_forwards_before_running_midword_hook() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdt".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyPress {
                key: Key::KEY_N,
            }]))
            .expect("seed key batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        let events = log.snapshot();
        let forward_pos = events
            .iter()
            .position(|event| matches!(
                event,
                RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_N.code()
            ))
            .expect("physical key must be forwarded");
        let switch_pos = events
            .iter()
            .position(|event| matches!(event, RecordedEvent::SwitchTo(Layout::Ru)))
            .expect("midword revision must switch layout");
        assert!(
            forward_pos < switch_pos,
            "midword hook must run only after forwarding: {events:?}"
        );
        assert_eq!(emitted_chars(&events), "привет".chars().collect::<Vec<char>>());
        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(app.lock().active_layout, Layout::Ru);
        assert_eq!(state.midword_guard.generation(), 1);
    }

    #[test]
    fn midword_hook_ignores_key_repeat_as_fresh_press() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        super::maybe_run_midword_revision(
            &app,
            &mut controller,
            &mut injector,
            &mut state,
            PlatformInputEvent::KeyRepeat { key: Key::KEY_N },
        )
        .expect("key repeat must be ignored by the midword hook");

        assert_eq!(
            state.midword_guard.generation(),
            0,
            "auto-repeat is not a fresh physical press"
        );
        assert!(state.midword_guard.can_attempt());
        assert_eq!(state.token, "ghbdtn", "repeat must not rebase the token");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert!(
            log.snapshot().is_empty(),
            "repeat must not emit or switch layout: {:?}",
            log.snapshot()
        );
    }

    #[test]
    fn backend_loop_forwards_key_repeat_without_running_midword_hook() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdt".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyRepeat {
                key: Key::KEY_N,
            }]))
            .expect("seed key repeat batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        let events = log.snapshot();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_N.code())),
            "KeyRepeat must still be forwarded as key input: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(_))),
            "KeyRepeat must not trigger a midword layout switch: {events:?}"
        );
        assert_eq!(
            state.token, "ghbdtn",
            "repeat character still accumulates in the token"
        );
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(
            state.midword_guard.generation(),
            0,
            "repeat must not open a fresh midword generation"
        );
        assert!(state.midword_guard.can_attempt());
    }

    struct FailingForwardInjector {
        inner: RecordingInjector,
    }

    impl Injector for FailingForwardInjector {
        fn emit_key_press(&mut self, _key: Key) -> Result<()> {
            anyhow::bail!("forward failed")
        }

        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.inner.emit_key_release(key)
        }

        fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
            self.inner.emit_char(layout, ch, caps_lock)
        }

        fn emit_key_clicks(&mut self, key: Key, count: usize) -> Result<()> {
            self.inner.emit_key_clicks(key, count)
        }

        fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
            self.inner.emit_keystrokes(keys)
        }

        fn backend_name(&self) -> &'static str {
            "failing-forward"
        }
    }

    #[test]
    fn backend_loop_does_not_run_midword_hook_when_forward_fails() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdt".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let mut injector = FailingForwardInjector {
            inner: RecordingInjector::new(log.clone()),
        };
        let mut controller = RecordingLayoutController::new(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyPress {
                key: Key::KEY_N,
            }]))
            .expect("seed key batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(app.lock().active_layout, Layout::EnUs);
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(log.snapshot().is_empty(), "failed forward must not trigger hook");
    }

    #[test]
    fn midword_hook_ignores_backspace_modifiers_and_releases() {
        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdtn".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let (mut injector, mut controller) = recording_rig(log.clone());

        for event in [
            PlatformInputEvent::KeyPress {
                key: Key::KEY_BACKSPACE,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFTSHIFT,
            },
            PlatformInputEvent::KeyRelease {
                key: Key::KEY_N,
            },
            PlatformInputEvent::KeyPress {
                key: Key::KEY_LEFT,
            },
        ] {
            super::maybe_run_midword_revision(
                &app,
                &mut controller,
                &mut injector,
                &mut state,
                event,
            )
            .expect("non-character events must not fail the hook");
        }

        assert_eq!(state.token, "ghbdtn");
        assert_eq!(state.token_layout, Layout::EnUs);
        assert_eq!(state.midword_guard.generation(), 0);
        assert!(state.midword_guard.can_attempt());
        assert!(
            log.snapshot().is_empty(),
            "backspace/modifiers/navigation/releases must not trigger midword"
        );
    }

    /// T5B: in grab mode the triggering press is forwarded before the mid-word
    /// revision runs, so that key is still down on the injector (uinput) when
    /// the revision retypes the replacement. The replacement's last physical
    /// key is the same key; without releasing the forwarded press first, the
    /// retype press is a duplicate and the final character is dropped.
    #[test]
    fn midword_revision_releases_forwarded_trigger_key_before_retype() {
        struct HeldKeyInjector {
            log: EventLog,
            held: std::collections::HashSet<u16>,
            dropped_duplicate_presses: usize,
        }

        impl Injector for HeldKeyInjector {
            fn emit_key_press(&mut self, key: Key) -> Result<()> {
                if !self.held.insert(key.code()) {
                    self.dropped_duplicate_presses += 1;
                    return Ok(());
                }
                self.log.push(RecordedEvent::EmitKeyPress(key.code()));
                Ok(())
            }

            fn emit_key_release(&mut self, key: Key) -> Result<()> {
                self.held.remove(&key.code());
                self.log.push(RecordedEvent::EmitKeyRelease(key.code()));
                Ok(())
            }

            fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
                self.log
                    .push(RecordedEvent::EmitChar(layout, ch, caps_lock));
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "held-key"
            }
        }

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdt".to_string();
        state.token_layout = Layout::EnUs;
        let log = EventLog::default();
        let mut injector = HeldKeyInjector {
            log: log.clone(),
            held: std::collections::HashSet::new(),
            dropped_duplicate_presses: 0,
        };
        let mut controller = RecordingLayoutController::new(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyPress {
                key: Key::KEY_N,
            }]))
            .expect("seed key batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        assert_eq!(state.token, "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(
            injector.dropped_duplicate_presses, 0,
            "forwarded trigger key must be released before the replacement retype"
        );
        let events = log.snapshot();
        let n_presses = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RecordedEvent::EmitKeyPress(code) if *code == Key::KEY_N.code()
                )
            })
            .count();
        assert_eq!(
            n_presses, 2,
            "forwarded trigger press and retyped last character must both be pressed: {events:?}"
        );
    }

    /// Fast rollover typing: while the previous physical key is still held
    /// (its release event is queued after the next press), a mid-word
    /// revision must release every still-held key used by the retype, not
    /// only the trigger key; otherwise the retype press for the earlier key
    /// is dropped as a duplicate and its letter is eaten.
    #[test]
    fn midword_revision_releases_rollover_held_keys_before_retype() {
        struct HeldKeyInjector {
            log: EventLog,
            held: std::collections::HashSet<u16>,
            dropped_duplicate_presses: usize,
        }

        impl Injector for HeldKeyInjector {
            fn emit_key_press(&mut self, key: Key) -> Result<()> {
                if !self.held.insert(key.code()) {
                    self.dropped_duplicate_presses += 1;
                    return Ok(());
                }
                self.log.push(RecordedEvent::EmitKeyPress(key.code()));
                Ok(())
            }

            fn emit_key_release(&mut self, key: Key) -> Result<()> {
                self.held.remove(&key.code());
                self.log.push(RecordedEvent::EmitKeyRelease(key.code()));
                Ok(())
            }

            fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
                self.log
                    .push(RecordedEvent::EmitChar(layout, ch, caps_lock));
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "held-key-rollover"
            }
        }

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.window_context_override = Some(None);
        let log = EventLog::default();
        let mut injector = HeldKeyInjector {
            log: log.clone(),
            held: std::collections::HashSet::new(),
            dropped_duplicate_presses: 0,
        };
        let mut controller = RecordingLayoutController::new(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        // G,H,B are forwarded and still held when D (the trigger) is
        // forwarded; "gh", "ghb" are rejected by the gate (source prefix
        // exists), while "ghbd" -> "прив" is target-prefix-only.
        sender
            .send(ReaderMessage::Batch(vec![
                PlatformInputEvent::KeyPress { key: Key::KEY_G },
                PlatformInputEvent::KeyPress { key: Key::KEY_H },
                PlatformInputEvent::KeyPress { key: Key::KEY_B },
                PlatformInputEvent::KeyPress { key: Key::KEY_D },
            ]))
            .expect("seed rollover batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        assert_eq!(state.token, "прив");
        assert_eq!(state.token_layout, Layout::Ru);
        assert_eq!(
            injector.dropped_duplicate_presses, 0,
            "all rollover-held retype keys must be released before retyping"
        );
        assert!(
            log.snapshot()
                .iter()
                .any(|event| matches!(event, RecordedEvent::SwitchTo(Layout::Ru))),
            "midword revision must switch to the target layout"
        );
    }

    /// mid-word revision при физически зажатом Shift, когда
    /// перенабор требует синтетических shift-кейстроков (CapsLock-факт).
    /// Зажатый Shift обязан отпускаться до перенабора: иначе каждый
    /// синтетический press Shift отбрасывается как дубликат, а синтетический
    /// release снимает физический Shift посреди перенабора (рассинхрон
    /// регистра).
    #[test]
    fn midword_revision_releases_held_shift_before_shifted_retype() {
        struct HeldKeyInjector {
            log: EventLog,
            held: std::collections::HashSet<u16>,
            dropped_duplicate_presses: usize,
        }

        impl Injector for HeldKeyInjector {
            fn emit_key_press(&mut self, key: Key) -> Result<()> {
                if !self.held.insert(key.code()) {
                    self.dropped_duplicate_presses += 1;
                    return Ok(());
                }
                self.log.push(RecordedEvent::EmitKeyPress(key.code()));
                Ok(())
            }

            fn emit_key_release(&mut self, key: Key) -> Result<()> {
                self.held.remove(&key.code());
                self.log.push(RecordedEvent::EmitKeyRelease(key.code()));
                Ok(())
            }

            fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
                self.log
                    .push(RecordedEvent::EmitChar(layout, ch, caps_lock));
                Ok(())
            }

            fn backend_name(&self) -> &'static str {
                "held-key-shift"
            }
        }

        let temp = tempfile::tempdir().expect("failed to create temp dir");
        let app = replace_daemon_app(midword_test_config(true, false), temp.path());
        let mut state = grab_runtime_state(Layout::EnUs);
        state.token = "ghbdt".to_string();
        state.token_layout = Layout::EnUs;
        // CapsLock-факт: каждый кейстрок перенабора синтезируется со Shift.
        state.modifiers.caps_lock = true;
        let log = EventLog::default();
        // Пользователь физически держит Shift (быстрый набор с заглавными).
        let mut injector = HeldKeyInjector {
            log: log.clone(),
            held: std::collections::HashSet::from([Key::KEY_LEFTSHIFT.code()]),
            dropped_duplicate_presses: 0,
        };
        let mut controller = RecordingLayoutController::new(log.clone());
        let (sender, receiver) = std::sync::mpsc::channel();
        sender
            .send(ReaderMessage::Batch(vec![PlatformInputEvent::KeyPress {
                key: Key::KEY_N,
            }]))
            .expect("seed key batch");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_watcher = stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let health = BackendHealth::new(5, 60000);
        run_backend_loop(
            app.clone(),
            receiver,
            Arc::new(AtomicUsize::new(0)),
            stop,
            &mut controller,
            &mut injector,
            &mut state,
            &health,
            None,
            None,
            false,
        )
        .expect("loop must exit cleanly on stop");

        // CapsLock-факт поднимает регистр перенабора на экране — регистр
        // токена здесь не является предметом проверки.
        assert_eq!(state.token.to_lowercase(), "привет");
        assert_eq!(state.token_layout, Layout::Ru);
        let events = log.snapshot();
        let shift_code = Key::KEY_LEFTSHIFT.code();
        assert_eq!(
            injector.dropped_duplicate_presses, 0,
            "the held Shift must be released before the shifted retype: {events:?}"
        );
        let first_shift_release = events
            .iter()
            .position(
                |event| matches!(event, RecordedEvent::EmitKeyRelease(code) if *code == shift_code),
            )
            .expect("the held Shift must be released before the retype");
        let first_shift_press = events
            .iter()
            .position(
                |event| matches!(event, RecordedEvent::EmitKeyPress(code) if *code == shift_code),
            )
            .expect("synthetic Shift presses must be accepted after the pre-release");
        assert!(
            first_shift_release < first_shift_press,
            "the Shift pre-release must precede every synthetic shift press: {events:?}"
        );
    }
}
