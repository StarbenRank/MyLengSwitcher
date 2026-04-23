use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, Device, EventType, InputEvent, InputEventKind, Key,
};
use myswitcher_config::{BackendConfig, BackendMode};
use myswitcher_core::{Decision, DecisionAction, DecisionContext, FieldKind, Layout};
use myswitcher_platform::{
    capture_active_window_context, create_layout_controller, detect_session_type, is_boundary,
    ActiveWindowContext, InjectionSuppressor, LayoutController, SessionType,
};
use parking_lot::Mutex;
use tracing::{error, info, warn};

use crate::app::DaemonApp;
use crate::health::BackendHealth;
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
    let mut devices = discover_keyboard_devices(&backend_config)?;
    let mut layout_controller = create_layout_controller(preferred_mode, Some(&backend_config));
    let backend_name = format!("evdev/{}", layout_controller.backend_name());
    let current_layout = layout_controller.current_layout().unwrap_or(Layout::EnUs);
    let virtual_keyboard = build_virtual_keyboard(&devices)?;

    // 3 failures, 5 second timeout (not 1s to avoid false positives when user is not typing)
    let health = BackendHealth::new(3, 5000);

    {
        let mut guard = app.lock();
        guard.backend_name = backend_name.clone();
        guard.active_layout = current_layout;
        guard.last_error = None;
    }

    let (sender, receiver) = mpsc::channel();
    for input_device in devices.drain(..) {
        spawn_reader_thread(input_device, sender.clone(), stop.clone());
    }
    drop(sender);

    thread::spawn(move || {
        info!("interactive backend started: {backend_name}");
        let mut state = RuntimeState::new(current_layout);
        let mut virtual_keyboard = virtual_keyboard;
        if let Err(error) = run_backend_loop(
            app.clone(),
            receiver,
            stop,
            &mut *layout_controller,
            &mut virtual_keyboard,
            &mut state,
            &health,
        ) {
            error!("interactive backend failed: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
        }
    });

    Ok(())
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
    let current_layout = layout_controller.current_layout().unwrap_or(Layout::EnUs);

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

fn run_backend_loop(
    app: Arc<Mutex<DaemonApp>>,
    receiver: mpsc::Receiver<ReaderMessage>,
    stop: Arc<AtomicBool>,
    layout_controller: &mut dyn LayoutController,
    virtual_keyboard: &mut VirtualDevice,
    state: &mut RuntimeState,
    health: &BackendHealth,
) -> Result<()> {
    while !stop.load(Ordering::Relaxed) {
        // Check backend health before processing
        if !health.is_healthy() {
            warn!("backend unhealthy, attempting recovery");
            if health.attempt_recovery() {
                info!("backend recovery successful");
                // Re-grab devices and re-create virtual keyboard on recovery
                let mut guard = app.lock();
                guard.last_error = Some("Backend was unhealthy, recovery attempted".to_string());
            }
        }

        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(ReaderMessage::Batch(events)) => {
                // Mark success on receiving events
                health.mark_success();

                for event in events {
                    let should_forward = handle_event(
                        app.clone(),
                        layout_controller,
                        virtual_keyboard,
                        state,
                        event,
                    )?;
                    if should_forward {
                        forward_physical_event(virtual_keyboard, event)?;
                    }
                }
            }
            Ok(ReaderMessage::Error(message)) => {
                // Mark failure on error
                health.mark_failure();
                warn!("{message}");
                app.lock().last_error = Some(message);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Check health on timeout to detect stale backend
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                health.mark_failure();
                bail!("all physical keyboard reader threads exited")
            }
        }
    }

    Ok(())
}

fn handle_event(
    app: Arc<Mutex<DaemonApp>>,
    layout_controller: &mut dyn LayoutController,
    virtual_keyboard: &mut VirtualDevice,
    state: &mut RuntimeState,
    event: InputEvent,
) -> Result<bool> {
    let InputEventKind::Key(key) = event.kind() else {
        return Ok(false);
    };

    let value = event.value();
    state.modifiers.update(key, value);

    if state.consume_suppressed_release(key, value) {
        return Ok(false);
    }

    let hotkeys = { app.lock().hotkeys.clone() };

    if hotkeys.convert_last_word.is_double_shift()
        && (key == Key::KEY_LEFTSHIFT || key == Key::KEY_RIGHTSHIFT)
    {
        if state.check_double_shift(value) {
            info!("DoubleShift detected, triggering last word conversion");
            state.mark_consumed_releases([key]);
            trigger_last_word_conversion(
                &app,
                layout_controller,
                virtual_keyboard,
                state,
                "DoubleShift",
            )?;
            return Ok(false);
        }
    }

    if value == 0 {
        return Ok(true);
    }

    if !matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT) {
        state.note_non_shift_keypress();
    }

    if let Some((action, consumed_keys)) = hotkeys.action_for_press(key, state.hotkey_modifiers()) {
        state.mark_consumed_releases(consumed_keys);
        execute_hotkey_action(
            &app,
            action,
            layout_controller,
            virtual_keyboard,
            state,
            key,
        )?;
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
        state.token_layout
    };

    let Some(ch) = key_to_char(
        token_layout,
        key,
        state.modifiers.shift,
        state.modifiers.caps_lock,
    ) else {
        state.clear_token();
        return Ok(true);
    };

    state.token_layout = token_layout;

    if is_boundary(ch) {
        if state.token.is_empty() {
            return Ok(true);
        }

        let token = state.token.clone();
        let decision = {
            let mut guard = app.lock();
            guard.process_token(&token, state.decision_context(state.token_layout, false))
        };

        let should_replace =
            matches!(decision.action, DecisionAction::Replace) && boundary_supports_replace(ch);

        if should_replace {
            let replacement = decision
                .replacement
                .clone()
                .ok_or_else(|| anyhow!("replace decision without replacement payload"))?;
            let target_layout = decision.target_layout.unwrap_or(state.token_layout);

            if let Err(error) = replace_last_token(ReplaceParams {
                virtual_keyboard,
                layout_controller,
                original_token: &token,
                boundary: Some(ch),
                replacement: &replacement,
                target_layout,
                caps_lock: state.modifiers.caps_lock,
                suppressor: &state.suppressor,
            }) {
                let mut guard = app.lock();
                guard.last_error = Some(error.to_string());
                guard.active_layout = state.token_layout;
            } else {
                let mut guard = app.lock();
                guard.active_layout = target_layout;
                guard.last_error = None;
                guard.mark_runtime_dirty();
                state.remember_auto_correction(token, decision.clone());
            }
        }

        state.clear_token();
        return Ok(true);
    }

    state.token.push(ch);
    Ok(true)
}

fn execute_hotkey_action(
    app: &Arc<Mutex<DaemonApp>>,
    action: crate::hotkeys::HotkeyAction,
    layout_controller: &mut dyn LayoutController,
    virtual_keyboard: &mut VirtualDevice,
    state: &mut RuntimeState,
    _key: Key,
) -> Result<()> {
    match action {
        crate::hotkeys::HotkeyAction::ConvertLastWord => {
            trigger_last_word_conversion(app, layout_controller, virtual_keyboard, state, "hotkey")
        }
        crate::hotkeys::HotkeyAction::ConvertSelection => {
            info!("Selection conversion hotkey pressed");
            let result = {
                let mut guard = app.lock();
                prepare_selected_text_conversion(&mut guard)
            };
            match result {
                Ok(Some(conversion)) if conversion.replacement != conversion.original => {
                    if let Err(error) = replace_selected_text(
                        virtual_keyboard,
                        layout_controller,
                        &conversion.replacement,
                        conversion.target_layout,
                        state.modifiers.caps_lock,
                        &state.suppressor,
                    ) {
                        warn!("Failed to inject selected text replacement: {}", error);
                        let mut guard = app.lock();
                        guard.last_error =
                            Some(format!("Selected text injection failed: {}", error));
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
                guard.active_layout
            };
            let next_layout = layout_controller
                .current_layout()
                .unwrap_or(current_layout)
                .opposite();
            layout_controller.switch_to(next_layout)?;
            let mut guard = app.lock();
            guard.switch_layout_state(next_layout);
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
    virtual_keyboard: &mut VirtualDevice,
    state: &mut RuntimeState,
    source: &str,
) -> Result<()> {
    info!("{source} triggered last-word conversion");
    let token = state.token.clone();
    let token_layout = state.token_layout;

    if token.is_empty() {
        info!("conversion hotkey pressed but token buffer is empty");
        return Ok(());
    }

    let mut guard = app.lock();
    let context = state.decision_context(token_layout, true);
    match guard.handle_convert_last_word(&token, context) {
        Ok(result) => {
            if result.replacement != token {
                info!("Converted '{}' -> '{}'", token, result.replacement);
                drop(guard);
                if let Err(error) = replace_last_token(ReplaceParams {
                    virtual_keyboard,
                    layout_controller,
                    original_token: &token,
                    boundary: None,
                    replacement: &result.replacement,
                    target_layout: result.target_layout,
                    caps_lock: state.modifiers.caps_lock,
                    suppressor: &state.suppressor,
                }) {
                    warn!("Failed to inject replacement: {}", error);
                    let mut guard = app.lock();
                    guard.last_error = Some(format!("Injection failed: {}", error));
                } else {
                    let mut guard = app.lock();
                    guard.observe_manual_correction(
                        &result.original,
                        &result.replacement,
                        result.target_layout,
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

/// Parameters for replace_last_token operation
struct ReplaceParams<'a> {
    virtual_keyboard: &'a mut VirtualDevice,
    layout_controller: &'a mut dyn LayoutController,
    original_token: &'a str,
    boundary: Option<char>,
    replacement: &'a str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &'a InjectionSuppressor,
}

fn replace_last_token(params: ReplaceParams<'_>) -> Result<()> {
    let ReplaceParams {
        virtual_keyboard,
        layout_controller,
        original_token,
        boundary,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
    } = params;

    let backspace_count = original_token.chars().count() + usize::from(boundary.is_some());
    let injected_text = match boundary {
        Some(ch) => format!("{}{}", replacement, ch),
        None => replacement.to_string(),
    };
    ensure_emittable_text(target_layout, &injected_text, caps_lock)?;

    // Используем safe_inject_text для атомарной проверки и mark
    myswitcher_platform::injection::safe_inject_text(suppressor, &injected_text, || {
        // Backspace оригинального токена
        for _ in 0..backspace_count {
            emit_key_click(virtual_keyboard, Key::KEY_BACKSPACE)?;
        }

        layout_controller.switch_to(target_layout)?;
        thread::sleep(Duration::from_millis(12));

        // Инъекция replacement + boundary
        let chars = replacement.chars().chain(boundary.into_iter());
        for ch in chars {
            emit_char(virtual_keyboard, target_layout, ch, caps_lock)?;
            suppressor.increment_injected();
            thread::sleep(InjectionSuppressor::injection_delay());
        }

        Ok(())
    })?;

    Ok(())
}

fn replace_selected_text(
    virtual_keyboard: &mut VirtualDevice,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
) -> Result<()> {
    ensure_emittable_text(target_layout, replacement, caps_lock)?;
    myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
        layout_controller.switch_to(target_layout)?;
        thread::sleep(Duration::from_millis(12));

        for ch in replacement.chars() {
            emit_char(virtual_keyboard, target_layout, ch, caps_lock)?;
            suppressor.increment_injected();
            thread::sleep(InjectionSuppressor::injection_delay());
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
        guard.active_layout
    }; // ← Mutex released here

    // Phase 2: Call backend WITHOUT holding the app mutex
    // This prevents deadlock if the backend needs to access shared resources
    let current_layout = layout_controller
        .current_layout()
        .unwrap_or(fallback_layout);

    // Phase 3: Update app state with new lock
    app.lock().active_layout = current_layout;

    Ok(current_layout)
}

fn forward_physical_event(virtual_keyboard: &mut VirtualDevice, event: InputEvent) -> Result<()> {
    if event.event_type() != EventType::KEY {
        return Ok(());
    }

    virtual_keyboard
        .emit(&[event])
        .context("failed to forward physical keyboard event")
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

        if lower_name.contains("myswitcher virtual keyboard") || lower_path.contains("uinput") {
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

    if devices.is_empty() {
        bail!(
            "no keyboard input devices were found; check /dev/input permissions or backend.monitored_devices"
        );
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

fn build_virtual_keyboard(devices: &[InputDevice]) -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<Key>::new();
    for input_device in devices {
        if let Some(supported) = input_device.device.supported_keys() {
            for key in supported.iter() {
                keys.insert(key);
            }
        }
    }

    keys.insert(Key::KEY_BACKSPACE);
    keys.insert(Key::KEY_LEFTSHIFT);
    keys.insert(Key::KEY_RIGHTSHIFT);

    VirtualDeviceBuilder::new()
        .context("failed to open /dev/uinput")?
        .name("MySwitcher Virtual Keyboard")
        .with_keys(&keys)
        .context("failed to configure virtual keyboard keys")?
        .build()
        .context("failed to create virtual keyboard")
}

fn spawn_reader_thread(
    mut input_device: InputDevice,
    sender: mpsc::Sender<ReaderMessage>,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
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

        info!(
            "grabbing keyboard device: {} ({})",
            input_device.name, input_device.path
        );

        while !stop.load(Ordering::Relaxed) {
            match input_device.device.fetch_events() {
                Ok(events) => {
                    let batch: Vec<_> = events.collect();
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
    });
}

fn boundary_supports_replace(ch: char) -> bool {
    matches!(ch, ' ' | '.' | ',' | ';' | ':' | '!' | '?' | ')' | '(')
}

fn is_editing_or_navigation_key(key: Key) -> bool {
    matches!(
        key,
        Key::KEY_DELETE
            | Key::KEY_ESC
            | Key::KEY_UP
            | Key::KEY_DOWN
            | Key::KEY_LEFT
            | Key::KEY_RIGHT
            | Key::KEY_HOME
            | Key::KEY_END
            | Key::KEY_PAGEUP
            | Key::KEY_PAGEDOWN
    )
}

fn emit_char(
    virtual_keyboard: &mut VirtualDevice,
    layout: Layout,
    ch: char,
    caps_lock: bool,
) -> Result<()> {
    // Для не-буквенных символов Caps Lock не влияет на вывод
    // char_to_keystroke internally handles this via KeyMapEntry::alpha flag
    let keystroke = char_to_keystroke(layout, ch, caps_lock)
        .ok_or_else(|| anyhow!("cannot emit unsupported character '{ch}'"))?;

    if keystroke.shift {
        emit_key_press(virtual_keyboard, Key::KEY_LEFTSHIFT)?;
    }

    emit_key_click(virtual_keyboard, keystroke.key)?;

    if keystroke.shift {
        emit_key_release(virtual_keyboard, Key::KEY_LEFTSHIFT)?;
    }

    Ok(())
}

fn ensure_emittable_text(layout: Layout, text: &str, caps_lock: bool) -> Result<()> {
    for ch in text.chars() {
        if char_to_keystroke(layout, ch, caps_lock).is_none() {
            bail!("cannot emit unsupported character '{ch}'");
        }
    }
    Ok(())
}

fn emit_key_press(virtual_keyboard: &mut VirtualDevice, key: Key) -> Result<()> {
    virtual_keyboard
        .emit(&[InputEvent::new(EventType::KEY, key.code(), 1)])
        .with_context(|| format!("failed to emit key press {}", key.code()))
}

fn emit_key_release(virtual_keyboard: &mut VirtualDevice, key: Key) -> Result<()> {
    virtual_keyboard
        .emit(&[InputEvent::new(EventType::KEY, key.code(), 0)])
        .with_context(|| format!("failed to emit key release {}", key.code()))
}

fn emit_key_click(virtual_keyboard: &mut VirtualDevice, key: Key) -> Result<()> {
    virtual_keyboard
        .emit(&[
            InputEvent::new(EventType::KEY, key.code(), 1),
            InputEvent::new(EventType::KEY, key.code(), 0),
        ])
        .with_context(|| format!("failed to emit key click {}", key.code()))
}

fn key_to_char(layout: Layout, key: Key, shift: bool, caps_lock: bool) -> Option<char> {
    KEYMAP
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.output(layout, shift, caps_lock))
}

fn char_to_keystroke(layout: Layout, ch: char, caps_lock: bool) -> Option<KeyStroke> {
    KEYMAP
        .iter()
        .find_map(|entry| entry.keystroke(layout, ch, caps_lock))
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
    Batch(Vec<InputEvent>),
    Error(String),
}

#[derive(Debug)]
struct RuntimeState {
    token: String,
    token_layout: Layout,
    token_window: Option<ActiveWindowContext>,
    consumed_release_keys: Vec<Key>,
    modifiers: ModifierState,
    suppressor: InjectionSuppressor,
    /// Track last shift press time for DoubleShift detection
    last_shift_press: Option<Instant>,
    /// Count pending shift taps in the current DoubleShift sequence.
    shift_press_count: u8,
    /// Any non-shift key between taps cancels DoubleShift detection.
    non_shift_between_shift_taps: bool,
    recent_auto_correction: Option<RecentAutoCorrection>,
}

impl RuntimeState {
    fn new(initial_layout: Layout) -> Self {
        Self {
            token: String::new(),
            token_layout: initial_layout,
            token_window: None,
            consumed_release_keys: Vec::new(),
            modifiers: ModifierState::default(),
            suppressor: InjectionSuppressor::new(),
            last_shift_press: None,
            shift_press_count: 0,
            non_shift_between_shift_taps: false,
            recent_auto_correction: None,
        }
    }

    fn clear_token(&mut self) {
        self.token.clear();
        self.token_window = None;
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

    fn note_non_shift_keypress(&mut self) {
        if self.shift_press_count > 0 {
            self.non_shift_between_shift_taps = true;
        }
    }

    /// Check if this is a deliberate DoubleShift gesture (two quick shift taps
    /// without other key presses between them).
    fn check_double_shift(&mut self, value: i32) -> bool {
        // We react only to key-down events and ignore repeats/releases.
        if value != 1 {
            return false;
        }

        let now = Instant::now();

        // Start a new sequence if previous tap is stale.
        if let Some(last_press) = self.last_shift_press {
            if now.duration_since(last_press).as_millis() > 500 {
                self.shift_press_count = 0;
                self.non_shift_between_shift_taps = false;
            }
        }

        if self.shift_press_count == 1 && !self.non_shift_between_shift_taps {
            self.shift_press_count = 0;
            self.last_shift_press = None;
            self.non_shift_between_shift_taps = false;
            return true;
        }

        self.shift_press_count = 1;
        self.last_shift_press = Some(now);
        self.non_shift_between_shift_taps = false;
        false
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

#[derive(Clone, Copy)]
struct KeyStroke {
    key: Key,
    shift: bool,
}

#[derive(Clone, Copy)]
struct KeyMapEntry {
    key: Key,
    en: [char; 2],
    ru: [char; 2],
    alpha: bool,
}

impl KeyMapEntry {
    const fn alpha(key: Key, en: [char; 2], ru: [char; 2]) -> Self {
        Self {
            key,
            en,
            ru,
            alpha: true,
        }
    }

    const fn symbol(key: Key, en: [char; 2], ru: [char; 2]) -> Self {
        Self {
            key,
            en,
            ru,
            alpha: false,
        }
    }

    fn output(self, layout: Layout, shift: bool, caps_lock: bool) -> char {
        let idx = if self.alpha {
            usize::from(shift ^ caps_lock)
        } else {
            usize::from(shift)
        };

        match layout {
            Layout::EnUs => self.en[idx],
            Layout::Ru => self.ru[idx],
        }
    }

    fn keystroke(self, layout: Layout, ch: char, caps_lock: bool) -> Option<KeyStroke> {
        let candidates = match layout {
            Layout::EnUs => self.en,
            Layout::Ru => self.ru,
        };

        if ch == candidates[0] {
            let shift = self.alpha && caps_lock;
            return Some(KeyStroke {
                key: self.key,
                shift,
            });
        }

        if ch == candidates[1] {
            let shift = if self.alpha { !caps_lock } else { true };
            return Some(KeyStroke {
                key: self.key,
                shift,
            });
        }

        None
    }
}

const KEYMAP: &[KeyMapEntry] = &[
    KeyMapEntry::symbol(Key::KEY_SPACE, [' ', ' '], [' ', ' ']),
    KeyMapEntry::symbol(Key::KEY_TAB, ['\t', '\t'], ['\t', '\t']),
    KeyMapEntry::symbol(Key::KEY_ENTER, ['\n', '\n'], ['\n', '\n']),
    KeyMapEntry::symbol(Key::KEY_1, ['1', '!'], ['1', '!']),
    KeyMapEntry::symbol(Key::KEY_2, ['2', '@'], ['2', '"']),
    KeyMapEntry::symbol(Key::KEY_3, ['3', '#'], ['3', '№']),
    KeyMapEntry::symbol(Key::KEY_4, ['4', '$'], ['4', ';']),
    KeyMapEntry::symbol(Key::KEY_5, ['5', '%'], ['5', '%']),
    KeyMapEntry::symbol(Key::KEY_6, ['6', '^'], ['6', ':']),
    KeyMapEntry::symbol(Key::KEY_7, ['7', '&'], ['7', '?']),
    KeyMapEntry::symbol(Key::KEY_8, ['8', '*'], ['8', '*']),
    KeyMapEntry::symbol(Key::KEY_9, ['9', '('], ['9', '(']),
    KeyMapEntry::symbol(Key::KEY_0, ['0', ')'], ['0', ')']),
    KeyMapEntry::symbol(Key::KEY_MINUS, ['-', '_'], ['-', '_']),
    KeyMapEntry::symbol(Key::KEY_EQUAL, ['=', '+'], ['=', '+']),
    KeyMapEntry::symbol(Key::KEY_GRAVE, ['`', '~'], ['ё', 'Ё']),
    KeyMapEntry::alpha(Key::KEY_Q, ['q', 'Q'], ['й', 'Й']),
    KeyMapEntry::alpha(Key::KEY_W, ['w', 'W'], ['ц', 'Ц']),
    KeyMapEntry::alpha(Key::KEY_E, ['e', 'E'], ['у', 'У']),
    KeyMapEntry::alpha(Key::KEY_R, ['r', 'R'], ['к', 'К']),
    KeyMapEntry::alpha(Key::KEY_T, ['t', 'T'], ['е', 'Е']),
    KeyMapEntry::alpha(Key::KEY_Y, ['y', 'Y'], ['н', 'Н']),
    KeyMapEntry::alpha(Key::KEY_U, ['u', 'U'], ['г', 'Г']),
    KeyMapEntry::alpha(Key::KEY_I, ['i', 'I'], ['ш', 'Ш']),
    KeyMapEntry::alpha(Key::KEY_O, ['o', 'O'], ['щ', 'Щ']),
    KeyMapEntry::alpha(Key::KEY_P, ['p', 'P'], ['з', 'З']),
    KeyMapEntry::symbol(Key::KEY_LEFTBRACE, ['[', '{'], ['х', 'Х']),
    KeyMapEntry::symbol(Key::KEY_RIGHTBRACE, [']', '}'], ['ъ', 'Ъ']),
    KeyMapEntry::alpha(Key::KEY_A, ['a', 'A'], ['ф', 'Ф']),
    KeyMapEntry::alpha(Key::KEY_S, ['s', 'S'], ['ы', 'Ы']),
    KeyMapEntry::alpha(Key::KEY_D, ['d', 'D'], ['в', 'В']),
    KeyMapEntry::alpha(Key::KEY_F, ['f', 'F'], ['а', 'А']),
    KeyMapEntry::alpha(Key::KEY_G, ['g', 'G'], ['п', 'П']),
    KeyMapEntry::alpha(Key::KEY_H, ['h', 'H'], ['р', 'Р']),
    KeyMapEntry::alpha(Key::KEY_J, ['j', 'J'], ['о', 'О']),
    KeyMapEntry::alpha(Key::KEY_K, ['k', 'K'], ['л', 'Л']),
    KeyMapEntry::alpha(Key::KEY_L, ['l', 'L'], ['д', 'Д']),
    KeyMapEntry::symbol(Key::KEY_SEMICOLON, [';', ':'], ['ж', 'Ж']),
    KeyMapEntry::symbol(Key::KEY_APOSTROPHE, ['\'', '"'], ['э', 'Э']),
    KeyMapEntry::symbol(Key::KEY_BACKSLASH, ['\\', '|'], ['\\', '/']),
    KeyMapEntry::alpha(Key::KEY_Z, ['z', 'Z'], ['я', 'Я']),
    KeyMapEntry::alpha(Key::KEY_X, ['x', 'X'], ['ч', 'Ч']),
    KeyMapEntry::alpha(Key::KEY_C, ['c', 'C'], ['с', 'С']),
    KeyMapEntry::alpha(Key::KEY_V, ['v', 'V'], ['м', 'М']),
    KeyMapEntry::alpha(Key::KEY_B, ['b', 'B'], ['и', 'И']),
    KeyMapEntry::alpha(Key::KEY_N, ['n', 'N'], ['т', 'Т']),
    KeyMapEntry::alpha(Key::KEY_M, ['m', 'M'], ['ь', 'Ь']),
    KeyMapEntry::symbol(Key::KEY_COMMA, [',', '<'], ['б', 'Б']),
    KeyMapEntry::symbol(Key::KEY_DOT, ['.', '>'], ['ю', 'Ю']),
    KeyMapEntry::symbol(Key::KEY_SLASH, ['/', '?'], ['.', ',']),
];

#[cfg(test)]
mod tests {
    use super::{char_to_keystroke, evdev_degraded_mode, key_to_char};
    use evdev::Key;
    use myswitcher_config::{BackendConfig, BackendMode};
    use myswitcher_core::Layout;
    use myswitcher_platform::SessionType;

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

    #[test]
    fn maps_key_to_char_for_english() {
        assert_eq!(
            key_to_char(Layout::EnUs, Key::KEY_R, false, false),
            Some('r')
        );
        assert_eq!(
            key_to_char(Layout::EnUs, Key::KEY_R, true, false),
            Some('R')
        );
    }

    #[test]
    fn maps_key_to_char_for_russian() {
        assert_eq!(key_to_char(Layout::Ru, Key::KEY_R, false, false), Some('к'));
        assert_eq!(key_to_char(Layout::Ru, Key::KEY_R, true, false), Some('К'));
    }

    #[test]
    fn resolves_keystroke_for_russian_letter() {
        let keystroke = char_to_keystroke(Layout::Ru, 'к', false).expect("russian char");
        assert_eq!(keystroke.key, Key::KEY_R);
        assert!(!keystroke.shift);
    }

    #[test]
    fn resolves_keystroke_for_russian_punctuation() {
        let keystroke = char_to_keystroke(Layout::Ru, ',', false).expect("comma");
        assert_eq!(keystroke.key, Key::KEY_SLASH);
        assert!(keystroke.shift);
    }
}
