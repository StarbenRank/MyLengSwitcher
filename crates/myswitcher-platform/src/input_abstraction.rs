use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, Device, EventType, InputEvent, Key, LedType,
};
use myswitcher_core::Layout;
use x11rb::{
    connection::Connection, protocol::xproto, protocol::xtest::ConnectionExt as XTestExt,
    rust_connection::RustConnection,
};

use crate::injection::InjectionSuppressor;

/// Physical mouse buttons tracked as word boundaries (Caramba parity).
///
/// Wheel (X11 detail 4/5, evdev REL_WHEEL) and side buttons are deliberately
/// excluded: they do not move the text caret the way a click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// Unified input event from any capture backend (evdev, X11 Record or a
/// passive evdev mouse reader).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformInputEvent {
    KeyPress {
        key: Key,
    },
    KeyRelease {
        key: Key,
    },
    // Repeat events are treated as Press for simplicity
    KeyRepeat {
        key: Key,
    },
    /// Mouse button press. Serves only as a word boundary — the mouse is
    /// never captured, replayed or otherwise disturbed.
    MousePress {
        button: MouseButton,
    },
    MouseRelease {
        button: MouseButton,
    },
    /// X5: указатель сместился при зажатой кнопке — кандидат на жест
    /// выделения текста. Движение без зажатой кнопки никогда не
    /// производится (игровые мыши дают тысячи motion/сек).
    MouseDragMotion {
        button: MouseButton,
    },
}

impl PlatformInputEvent {
    /// The key of a key event; `None` for mouse events.
    pub fn key(&self) -> Option<Key> {
        match *self {
            PlatformInputEvent::KeyPress { key }
            | PlatformInputEvent::KeyRelease { key }
            | PlatformInputEvent::KeyRepeat { key } => Some(key),
            PlatformInputEvent::MousePress { .. }
            | PlatformInputEvent::MouseRelease { .. }
            | PlatformInputEvent::MouseDragMotion { .. } => None,
        }
    }

    /// Press-phase *key* event (press or auto-repeat). Mouse events are not
    /// press-phase keystrokes and are never counted as such.
    pub fn is_press(&self) -> bool {
        matches!(
            self,
            PlatformInputEvent::KeyPress { .. } | PlatformInputEvent::KeyRepeat { .. }
        )
    }

    pub fn is_release(&self) -> bool {
        matches!(self, PlatformInputEvent::KeyRelease { .. })
    }
}

/// Convert an evdev InputEvent into a PlatformInputEvent.
pub fn evdev_to_platform(event: &InputEvent) -> Option<PlatformInputEvent> {
    if event.event_type() != EventType::KEY {
        return None;
    }
    let key = Key::new(event.code());
    match event.value() {
        0 => Some(PlatformInputEvent::KeyRelease { key }),
        1 => Some(PlatformInputEvent::KeyPress { key }),
        2 => Some(PlatformInputEvent::KeyRepeat { key }),
        _ => None,
    }
}

/// Convert an evdev InputEvent from a passive mouse reader into a mouse
/// `PlatformInputEvent`.
///
/// Only physical mouse buttons (BTN_LEFT/BTN_MIDDLE/BTN_RIGHT) produce
/// events. Motion, wheel and side buttons are ignored so that the passive
/// reader forwards clicks only and never anything replayable.
pub fn evdev_button_to_platform(event: &InputEvent) -> Option<PlatformInputEvent> {
    if event.event_type() != EventType::KEY {
        return None;
    }
    let button = match Key::new(event.code()) {
        Key::BTN_LEFT => MouseButton::Left,
        Key::BTN_MIDDLE => MouseButton::Middle,
        Key::BTN_RIGHT => MouseButton::Right,
        _ => return None,
    };
    match event.value() {
        0 => Some(PlatformInputEvent::MouseRelease { button }),
        1 => Some(PlatformInputEvent::MousePress { button }),
        _ => None,
    }
}

/// D25: множество одновременно зажатых физических кнопок мыши.
/// Каждая кнопка учитывается независимо: нажатие второй не затирает первую,
/// отпускание одной не сбрасывает другую. Движение атрибутируется первой
/// (в фиксированном порядке Left, Middle, Right) всё ещё зажатой кнопке.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PressedButtons {
    mask: u8,
}

impl PressedButtons {
    pub fn new() -> Self {
        Self { mask: 0 }
    }

    fn bit(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 1 << 0,
            MouseButton::Middle => 1 << 1,
            MouseButton::Right => 1 << 2,
        }
    }

    pub fn press(&mut self, button: MouseButton) {
        self.mask |= Self::bit(button);
    }

    pub fn release(&mut self, button: MouseButton) {
        self.mask &= !Self::bit(button);
    }

    /// Первая всё ещё зажатая кнопка в порядке Left, Middle, Right.
    pub fn first(&self) -> Option<MouseButton> {
        [MouseButton::Left, MouseButton::Middle, MouseButton::Right]
            .into_iter()
            .find(|button| self.mask & Self::bit(*button) != 0)
    }
}

/// Общее состояние зажатых кнопок для нескольких evdev-узлов одного
/// физического устройства (сплит-тачпад: BTN_LEFT приходит с одного узла,
/// ABS-оси движения — с другого). Каждый узел держит собственный
/// [`MouseDragTracker`], но решение «кнопка зажата» и атрибуция движения
/// берутся из этой разделяемой маски.
#[derive(Debug, Clone, Default)]
pub struct SharedMouseButtons {
    mask: Arc<AtomicU8>,
    /// Поколение маски: меняется на каждом реальном press/release. Трекер
    /// другого узла (event5) не видит release, пришедший на event4, поэтому
    /// по смене поколения сбрасывает старое ABS-накопление перед новым жестом.
    generation: Arc<AtomicU64>,
}

impl SharedMouseButtons {
    pub fn new() -> Self {
        Self::default()
    }

    fn bit(button: MouseButton) -> u8 {
        PressedButtons::bit(button)
    }

    fn first_in_mask(mask: u8) -> Option<MouseButton> {
        [MouseButton::Left, MouseButton::Middle, MouseButton::Right]
            .into_iter()
            .find(|button| mask & Self::bit(*button) != 0)
    }

    pub fn press(&self, button: MouseButton) {
        let bit = Self::bit(button);
        let previous = self.mask.fetch_or(bit, Ordering::SeqCst);
        let updated = previous | bit;
        // Поколение меняется только при смене атрибуции (first): нажатие
        // второй кнопки при уже зажатой первой не рвёт текущий ABS-жест.
        if Self::first_in_mask(previous) != Self::first_in_mask(updated) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn release(&self, button: MouseButton) {
        let bit = Self::bit(button);
        let previous = self.mask.fetch_and(!bit, Ordering::SeqCst);
        let updated = previous & !bit;
        if Self::first_in_mask(previous) != Self::first_in_mask(updated) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Первая всё ещё зажатая кнопка в порядке Left, Middle, Right.
    pub fn first(&self) -> Option<MouseButton> {
        Self::first_in_mask(self.mask.load(Ordering::SeqCst))
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

/// Minimum accumulated absolute touchpad movement (raw evdev units) before
/// a held-button absolute drag is reported as `MouseDragMotion`.
///
/// Raw units are device-specific and approximate: typical multitouch
/// touchpads report ABS_MT_POSITION_X/Y over a few thousand units across the
/// full surface, so 50 units is roughly a couple of millimetres. It is large
/// enough to ignore finger jitter and small enough to detect a real drag.
pub const TOUCH_ABS_DRAG_THRESHOLD: i32 = 50;

/// ABS_X / ABS_Y axis indices (also shared by ABS_MT_POSITION_X/Y).
const ABS_AXIS_X: usize = 0;
const ABS_AXIS_Y: usize = 1;

/// X5: stateful-маппер пассивного evdev-ридера мыши. Кроме кликов
/// (как [`evdev_button_to_platform`]) производит `MouseDragMotion` —
/// REL_X/REL_Y либо абсолютные оси тачпада (ABS_X/ABS_Y,
/// ABS_MT_POSITION_X/ABS_MT_POSITION_Y) при зажатой кнопке; движение без
/// кнопки и мультитач-скролл молча отбрасываются.
pub struct MouseDragTracker {
    held: PressedButtons,
    /// Зажатые кнопки, разделяемые с трекерами других узлов того же
    /// устройства; drag-движение атрибутируется по этой маске.
    shared_buttons: SharedMouseButtons,
    /// Маска активных мультипальцевых инструментов (BTN_TOOL_DOUBLETAP и
    /// т.п.): пока она ненулевая, абсолютное движение подавляется.
    multi_tool_mask: u8,
    /// Последняя абсолютная координата по каждой оси тачпада.
    abs_last: [Option<i32>; 2],
    /// Накопленная абсолютная дельта от начального снимка координат.
    abs_accumulated: i32,
    /// Порог превышен — каждый следующий ABS-событийный отсчёт даёт drag.
    abs_armed: bool,
    /// Кнопка, которой атрибутировано текущее ABS-накопление.
    abs_button: Option<MouseButton>,
    /// Поколение shared-маски на момент текущего ABS-жеста: release мог
    /// прийти на другой узел, поэтому смену поколения видим только здесь.
    abs_generation: u64,
}

impl MouseDragTracker {
    pub fn new() -> Self {
        Self::with_shared_buttons(SharedMouseButtons::new())
    }

    /// Трекер узла, разделяющий состояние кнопок с другими узлами того же
    /// устройства: BTN_LEFT может прийти с одного evdev-узла, а ABS-движение
    /// тачпада — с другого (одна libinput-группа, два event-узла).
    pub fn with_shared_buttons(shared_buttons: SharedMouseButtons) -> Self {
        Self {
            held: PressedButtons::new(),
            shared_buttons,
            multi_tool_mask: 0,
            abs_last: [None; 2],
            abs_accumulated: 0,
            abs_armed: false,
            abs_button: None,
            abs_generation: 0,
        }
    }

    fn reset_abs(&mut self) {
        self.abs_last = [None; 2];
        self.abs_accumulated = 0;
        self.abs_armed = false;
        self.abs_button = None;
    }

    fn tool_bit(key: Key) -> Option<u8> {
        match key {
            Key::BTN_TOOL_DOUBLETAP => Some(1 << 0),
            Key::BTN_TOOL_TRIPLETAP => Some(1 << 1),
            Key::BTN_TOOL_QUADTAP => Some(1 << 2),
            Key::BTN_TOOL_QUINTTAP => Some(1 << 3),
            _ => None,
        }
    }

    pub fn map(&mut self, event: &InputEvent) -> Option<PlatformInputEvent> {
        match event.event_type() {
            EventType::KEY => {
                let key = Key::new(event.code());
                if let Some(bit) = Self::tool_bit(key) {
                    match event.value() {
                        1 => {
                            self.multi_tool_mask |= bit;
                            self.reset_abs();
                        }
                        0 => {
                            self.multi_tool_mask &= !bit;
                            self.reset_abs();
                        }
                        _ => {}
                    }
                    return None;
                }
                let button = match key {
                    Key::BTN_LEFT => MouseButton::Left,
                    Key::BTN_MIDDLE => MouseButton::Middle,
                    Key::BTN_RIGHT => MouseButton::Right,
                    _ => return None,
                };
                match event.value() {
                    1 => {
                        let before = self.held.first();
                        self.held.press(button);
                        self.shared_buttons.press(button);
                        if before != self.held.first() {
                            self.reset_abs();
                        }
                        Some(PlatformInputEvent::MousePress { button })
                    }
                    0 => {
                        let before = self.held.first();
                        self.held.release(button);
                        self.shared_buttons.release(button);
                        if before != self.held.first() {
                            self.reset_abs();
                        }
                        Some(PlatformInputEvent::MouseRelease { button })
                    }
                    _ => None,
                }
            }
            EventType::RELATIVE => {
                // REL_X = 0, REL_Y = 1; колесо и прочие REL — не drag.
                if matches!(event.code(), 0 | 1) {
                    self.shared_buttons
                        .first()
                        .map(|button| PlatformInputEvent::MouseDragMotion { button })
                } else {
                    None
                }
            }
            EventType::ABSOLUTE => {
                // ABS_X = 0, ABS_Y = 1, ABS_MT_POSITION_X = 53,
                // ABS_MT_POSITION_Y = 54.
                if self.multi_tool_mask != 0 {
                    self.reset_abs();
                    return None;
                }
                let Some(button) = self.shared_buttons.first() else {
                    self.reset_abs();
                    return None;
                };
                let axis = match event.code() {
                    0 | 53 => ABS_AXIS_X,
                    1 | 54 => ABS_AXIS_Y,
                    _ => return None,
                };
                // Release мог прийти на парный узел, поэтому
                // ориентируемся на поколение общей маски кнопок, а не только
                // на локальный abs_button (иначе второй drag начинался бы
                // сразу вооружённым со старой базой).
                let generation = self.shared_buttons.generation();
                if self.abs_generation != generation {
                    self.reset_abs();
                    self.abs_generation = generation;
                }
                if self.abs_button != Some(button) {
                    self.reset_abs();
                    self.abs_button = Some(button);
                }
                let value = event.value();
                let Some(last) = self.abs_last[axis] else {
                    // Первый снимок координаты после нажатия кнопки — база,
                    // сам по себе движение не порождает.
                    self.abs_last[axis] = Some(value);
                    return None;
                };
                self.abs_last[axis] = Some(value);
                let delta = (value - last).saturating_abs();
                self.abs_accumulated = self.abs_accumulated.saturating_add(delta);
                if self.abs_armed || self.abs_accumulated >= TOUCH_ABS_DRAG_THRESHOLD {
                    self.abs_armed = true;
                    Some(PlatformInputEvent::MouseDragMotion { button })
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

impl Default for MouseDragTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert an X11 button number (the `detail` of ButtonPress/ButtonRelease)
/// into a physical mouse button. Wheel buttons (4/5) and side buttons do not
/// move the caret and are ignored.
pub fn x11_button_to_mouse(detail: u8) -> Option<MouseButton> {
    match detail {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Right),
        _ => None,
    }
}

/// Convert an X11 keycode (usually evdev code + 8) into an evdev Key.
pub fn x11_keycode_to_evdev(x11_keycode: u8) -> Option<Key> {
    let code = x11_keycode.saturating_sub(8);
    let key = Key::new(code.into());
    // Sanity check: only return if code is in a reasonable range for keyboard keys
    if code > 0 && code <= 248 {
        Some(key)
    } else {
        None
    }
}

/// Trait for injecting keystrokes, abstracting over uinput and X11 XTest.
pub trait Injector: Send {
    fn emit_key_press(&mut self, key: Key) -> Result<()>;
    fn emit_key_release(&mut self, key: Key) -> Result<()>;
    fn emit_key_click(&mut self, key: Key) -> Result<()> {
        // Q15a: release выполняется даже при ошибке press — сорванный press
        // не должен оставлять клавишу зажатой системно; наверх уходит
        // первая ошибка (press), не ошибка release.
        let press_res = self.emit_key_press(key);
        let rel_res = self.emit_key_release(key);
        press_res.and(rel_res)
    }
    fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
        let keystroke = char_to_keystroke(layout, ch, caps_lock)
            .ok_or_else(|| anyhow!("cannot emit unsupported character in target layout"))?;
        let pressed_shift = keystroke.shift;
        if pressed_shift {
            self.emit_key_press(Key::KEY_LEFTSHIFT)?;
        }
        // H7: клик может сорваться (устройство отцепилось, XTest умер) —
        // отпускание модификатора выполняется при ЛЮБОМ исходе клика
        // (best-effort), иначе ошибка инжекции оставляет Shift зажатым
        // системно. Наверх уходит первая ошибка (клика), не release-ошибка.
        let click_result = self.emit_key_click(keystroke.key);
        if pressed_shift {
            let release_result = self.emit_key_release(Key::KEY_LEFTSHIFT);
            click_result.and(release_result)?;
        } else {
            click_result?;
        }
        Ok(())
    }
    /// Пачка кликов одной клавиши: фаза стирания backspace'ами без пауз между
    /// событиями (K6). Дефолт — последовательные emit_key_click (соблюдает
    /// встроенные задержки реализации); uinput-реализация переопределяет:
    /// все пары press/release уходят одним write'ом, что сужает окно гонки
    /// между стиранием и вводом пользователя.
    fn emit_key_clicks(&mut self, key: Key, count: usize) -> Result<()> {
        for _ in 0..count {
            self.emit_key_click(key)?;
        }
        Ok(())
    }
    /// Пачка кейстроков перенабора (K11): фаза перенабора замены без пауз
    /// между символами — демон больше не вставляет per_char_delay, реализации
    /// сами определяют темп. Дефолт — посимвольный цикл (shift-press →
    /// click → shift-release), ровно порядок событий emit_char:
    /// X11TestInjector наследует его, его встроенная задержка 12 мс/событие
    /// (emit_key_press/release) сохраняет темп. UinputInjector переопределяет:
    /// все press/release уходят одним write'ом (один SYN_REPORT), как
    /// emit_key_clicks для backspace (K6) — пользовательский ввод не
    /// вписывается между символами перенабора.
    fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
        for keystroke in keys {
            let pressed_shift = keystroke.shift;
            if pressed_shift {
                self.emit_key_press(Key::KEY_LEFTSHIFT)?;
            }
            // H7: как emit_char — release модификатора при любом исходе
            // клика, наверх уходит первая ошибка.
            let click_result = self.emit_key_click(keystroke.key);
            if pressed_shift {
                let release_result = self.emit_key_release(Key::KEY_LEFTSHIFT);
                click_result.and(release_result)?;
            } else {
                click_result?;
            }
        }
        Ok(())
    }
    /// Тап Ctrl+V одним батчем (K12a, паритет Caramba paste_text_action —
    /// вектор {VK_LCONTROL, 'V'} одним SendInput): CTRL down → V press →
    /// V release → CTRL up. Отдельный метод, а не emit_keystrokes:
    /// KeyStroke выражает только shift-модификатор вокруг клика, удержание
    /// CTRL между нажатием и отпусканием V выразить нельзя. Дефолт —
    /// три вызова press/click/release (X11TestInjector наследует его);
    /// UinputInjector переопределяет: все четыре события одним write'ом
    /// (один SYN_REPORT), как emit_key_clicks/emit_keystrokes (K6/K11).
    fn emit_ctrl_v(&mut self) -> Result<()> {
        self.emit_key_press(Key::KEY_LEFTCTRL)?;
        // H7: отпускание CTRL — при любом исходе клика V, иначе сорванная
        // инжекция оставляет Ctrl зажатым системно.
        let click_result = self.emit_key_click(Key::KEY_V);
        let release_result = self.emit_key_release(Key::KEY_LEFTCTRL);
        click_result.and(release_result)
    }
    fn backend_name(&self) -> &'static str;
}

/// События пачки кликов одной клавиши: `count` пар press/release подряд.
/// Отдельная чистая функция — чтобы порядок батча (press, release, press, ...)
/// проверялся юнит-тестом без /dev/uinput.
pub fn key_click_batch_events(key: Key, count: usize) -> Vec<InputEvent> {
    let mut events = Vec::with_capacity(count * 2);
    for _ in 0..count {
        events.push(InputEvent::new(EventType::KEY, key.code(), 1));
        events.push(InputEvent::new(EventType::KEY, key.code(), 0));
    }
    events
}

/// События пачки кейстроков перенабора (K11): для каждого keystroke —
/// shift-press (если нужен), key press, key release, shift-release (если
/// нужен). Порядок ровно такой, как у посимвольного emit_char-цикла, без
/// пауз — вся пачка уходит одним write'ом (один SYN_REPORT). Shift-группировка
/// посимвольная (без «залипания» между символами) — как в emit_char.
/// Отдельная чистая функция — чтобы порядок и shift-флаги батча проверялись
/// юнит-тестом без /dev/uinput.
pub fn keystroke_batch_events(keys: &[KeyStroke]) -> Vec<InputEvent> {
    let mut events = Vec::with_capacity(keys.len() * 4);
    for keystroke in keys {
        if keystroke.shift {
            events.push(InputEvent::new(
                EventType::KEY,
                Key::KEY_LEFTSHIFT.code(),
                1,
            ));
        }
        events.push(InputEvent::new(EventType::KEY, keystroke.key.code(), 1));
        events.push(InputEvent::new(EventType::KEY, keystroke.key.code(), 0));
        if keystroke.shift {
            events.push(InputEvent::new(
                EventType::KEY,
                Key::KEY_LEFTSHIFT.code(),
                0,
            ));
        }
    }
    events
}

/// События тапа Ctrl+V (K12a, паритет Caramba paste_text_action): CTRL down →
/// V press → V release → CTRL up — вставка из CLIPBOARD, куда paste-путь
/// уже записал replacement. Отдельная чистая функция — чтобы порядок и коды
/// батча проверялись юнит-тестом без /dev/uinput.
pub fn ctrl_v_batch_events() -> Vec<InputEvent> {
    vec![
        InputEvent::new(EventType::KEY, Key::KEY_LEFTCTRL.code(), 1),
        InputEvent::new(EventType::KEY, Key::KEY_V.code(), 1),
        InputEvent::new(EventType::KEY, Key::KEY_V.code(), 0),
        InputEvent::new(EventType::KEY, Key::KEY_LEFTCTRL.code(), 0),
    ]
}

/// События аварийного отпускания клавиш Ctrl+V: используются как
/// защитная очистка, если батч нажатия не удалось записать в uinput
/// (иначе возможное залипание V/CTRL дало бы авто-повтор Ctrl+V).
pub fn ctrl_v_release_events() -> Vec<InputEvent> {
    vec![
        InputEvent::new(EventType::KEY, Key::KEY_V.code(), 0),
        InputEvent::new(EventType::KEY, Key::KEY_LEFTCTRL.code(), 0),
    ]
}

/// Injector using Linux uinput (evdev virtual device).
pub struct UinputInjector {
    device: VirtualDevice,
}

impl UinputInjector {
    pub fn from_devices(devices: &[&Device]) -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for device in devices {
            if let Some(supported) = device.supported_keys() {
                for key in supported.iter() {
                    keys.insert(key);
                }
            }
        }
        keys.insert(Key::KEY_BACKSPACE);
        keys.insert(Key::KEY_LEFTSHIFT);
        keys.insert(Key::KEY_RIGHTSHIFT);

        let device = VirtualDeviceBuilder::new()
            .context("failed to open /dev/uinput")?
            .name("MySwitcher Virtual Keyboard")
            .with_keys(&keys)
            .context("failed to configure virtual keyboard keys")?
            .build()
            .context("failed to create virtual keyboard")?;

        Ok(Self { device })
    }
}

impl Injector for UinputInjector {
    fn emit_key_press(&mut self, key: Key) -> Result<()> {
        self.device
            .emit(&[InputEvent::new(EventType::KEY, key.code(), 1)])
            .with_context(|| format!("uinput: failed to emit key press {}", key.code()))
    }

    fn emit_key_release(&mut self, key: Key) -> Result<()> {
        self.device
            .emit(&[InputEvent::new(EventType::KEY, key.code(), 0)])
            .with_context(|| format!("uinput: failed to emit key release {}", key.code()))
    }

    fn emit_key_clicks(&mut self, key: Key, count: usize) -> Result<()> {
        // K6: вся пачка одним write'ом (один SYN_REPORT): стирающая фаза
        // автозамены почти мгновенна, гонка с набираемым текстом сводится
        // к микро-окну между решением и этим write'ом.
        if count == 0 {
            return Ok(());
        }
        let events = key_click_batch_events(key, count);
        self.device.emit(&events).with_context(|| {
            format!(
                "uinput: failed to emit {count} clicks of key {}",
                key.code()
            )
        })
    }

    fn emit_keystrokes(&mut self, keys: &[KeyStroke]) -> Result<()> {
        // K11: весь перенабор одним write'ом (один SYN_REPORT), как батч
        // backspace'ов (K6): посимвольный per_char_delay исчезает,
        // пользовательский ввод не вписывается между символами перенабора.
        if keys.is_empty() {
            return Ok(());
        }
        let events = keystroke_batch_events(keys);
        self.device
            .emit(&events)
            .with_context(|| format!("uinput: failed to emit a batch of {} keystrokes", keys.len()))
    }

    fn emit_ctrl_v(&mut self) -> Result<()> {
        // K12a: весь тап Ctrl+V одним write'ом (один SYN_REPORT), как батчи
        // backspace'ов (K6) и перенабора (K11): приложение получает связку
        // Ctrl+V атомарно — пользовательский ввод не вписывается между
        // CTRL down и отпусканием V.
        let events = ctrl_v_batch_events();
        match self.device.emit(&events) {
            Ok(()) => Ok(()),
            Err(error) => {
                // Защитная очистка: при частичном сбое не оставляем V/CTRL
                // зажатыми (иначе возможен авто-повтор Ctrl+V в приложении).
                let _ = self.device.emit(&ctrl_v_release_events());
                Err(error).context("uinput: failed to emit Ctrl+V paste batch")
            }
        }
    }

    fn backend_name(&self) -> &'static str {
        "uinput"
    }
}

/// Injector using X11 XTest extension.
pub struct X11TestInjector {
    conn: RustConnection,
    delay_ms: u64,
    /// Shared with the RECORD capture thread: every emitted event is marked
    /// as ours so the capture does not feed it back as user input.
    suppressor: InjectionSuppressor,
}

impl X11TestInjector {
    pub fn new(suppressor: InjectionSuppressor) -> Result<Self> {
        let (conn, _) = RustConnection::connect(None)
            .context("failed to connect to X11 server for XTest injection")?;
        // Verify XTest is available
        let reply = conn
            .xtest_get_version(2, 2)
            .context("failed to query XTest version")?
            .reply()
            .context("XTest version query failed")?;
        tracing::info!(
            "XTest version: {}.{}",
            reply.major_version,
            reply.minor_version
        );
        Ok(Self {
            conn,
            delay_ms: 12,
            suppressor,
        })
    }
}

impl Injector for X11TestInjector {
    fn emit_key_press(&mut self, key: Key) -> Result<()> {
        // Own-event marker: the RECORD capture must not reprocess this
        // injected press as user input (guard covers error paths too).
        let _injection = self.suppressor.begin_injection();
        let x11_keycode = key.code().saturating_add(8) as u8;
        self.conn
            .xtest_fake_input(xproto::KEY_PRESS_EVENT, x11_keycode, 0, 0, 0, 0, 0)
            .context("XTest: failed to send key press")?
            .check()
            .context("XTest key press failed")?;
        self.conn
            .flush()
            .context("failed to flush X11 output buffer")?;
        thread::sleep(Duration::from_millis(self.delay_ms));
        Ok(())
    }

    fn emit_key_release(&mut self, key: Key) -> Result<()> {
        let _injection = self.suppressor.begin_injection();
        let x11_keycode = key.code().saturating_add(8) as u8;
        self.conn
            .xtest_fake_input(xproto::KEY_RELEASE_EVENT, x11_keycode, 0, 0, 0, 0, 0)
            .context("XTest: failed to send key release")?
            .check()
            .context("XTest key release failed")?;
        self.conn
            .flush()
            .context("failed to flush X11 output buffer")?;
        thread::sleep(Duration::from_millis(self.delay_ms));
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "x11-xtest"
    }
}

// ---------------------------------------------------------------------------
// K12c: фактический CapsLock по LED физических клавиатур
// ---------------------------------------------------------------------------

/// Эффективный CapsLock для инъекции замены: LED-факт приоритетнее
/// tracked-модели (ModifierState.caps_lock демона). Системные хоткеи и
/// композитор могут переключать CapsLock мимо KEY_CAPSLOCK-событий —
/// инъекция по рассинхронизированной tracked-модели даёт «все буквы
/// заглавные» (или наоборот). `fact = None` — факт недоступен (нет доступа
/// к /dev/input, ни одного читаемого устройства): откат к tracked.
pub fn effective_caps_lock(tracked: bool, fact: Option<bool>) -> bool {
    fact.unwrap_or(tracked)
}

/// Фактическое состояние CapsLock по LED_CAPSL физических клавиатур.
///
/// Читает EVIOCGLED (`Device::get_led_state` из evdev) с каждого
/// физического клавиатурного устройства ([`is_led_query_keyboard`],
/// собственное uinput-устройство демона исключено). Свечение LED_CAPSL
/// хотя бы на одном читаемом устройстве — `Some(true)`, ни на одном —
/// `Some(false)`. Ни одного читаемого клавиатурного устройства (среда без
/// /dev/input, права, все запросы упали) — `None`: вызывающий код откатывается
/// к tracked-модели ([`effective_caps_lock`]).
///
/// Устройств может быть несколько (встроенная клавиатура + USB): композиторы
/// синхронизируют LED по всем клавиатурам группы, но рассинхрон отдельных
/// устройств возможен — консервативная политика «хотя бы один ON».
pub fn query_physical_caps_lock() -> Option<bool> {
    // M14: обнаружение устройств кэшируется (enumerate один раз), LED же
    // перечитывается СВЕЖИМ с каждого устройства на каждый вызов — K12c
    // инжектит по факту, кэшировать состояние нельзя.
    let mut cache = caps_probe_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.needs_discovery() {
        cache.store(discover_caps_devices());
    }

    let mut readable = false;
    let mut any_on = false;
    let mut dead_paths: Vec<PathBuf> = Vec::new();
    for (path, device) in cache.entries_mut() {
        // EVIOCGLED: снимок LED-разрядов устройства на текущий момент.
        match device.get_led_state() {
            Ok(leds) => {
                readable = true;
                if leds.contains(LedType::LED_CAPSL) {
                    any_on = true;
                }
            }
            Err(_) => {
                // M14: ошибка чтения — одно переоткрытие устройства и
                // повторное чтение; не помогло — устройство выбывает из
                // кэша (следующий вызов переобнаружит набор заново).
                match Device::open(path.as_path()).and_then(|reopened| {
                    let leds = reopened.get_led_state()?;
                    *device = reopened;
                    Ok(leds)
                }) {
                    Ok(leds) => {
                        readable = true;
                        if leds.contains(LedType::LED_CAPSL) {
                            any_on = true;
                        }
                    }
                    Err(_) => dead_paths.push(path.clone()),
                }
            }
        }
    }
    for path in &dead_paths {
        cache.drop_path(path);
    }
    readable.then_some(any_on)
}

/// M14: кэш обнаружения клавиатур для LED-пробы. Чистое ядро (без evdev):
/// `needs_discovery` — список пуст (первый вызов либо все устройства
/// выбыли); `store` заполняет список; `drop_path` убирает одно устройство.
/// Дженерик по типу дескриптора — чтобы семантика кэша тестировалась без
/// /dev/input; прод использует `DiscoveredDevices<evdev::Device>`.
struct DiscoveredDevices<D> {
    entries: Vec<(PathBuf, D)>,
}

impl<D> DiscoveredDevices<D> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    fn needs_discovery(&self) -> bool {
        self.entries.is_empty()
    }

    fn store(&mut self, entries: Vec<(PathBuf, D)>) {
        self.entries = entries;
    }

    fn drop_path(&mut self, path: &PathBuf) {
        self.entries.retain(|(known, _)| known != path);
    }

    fn entries_mut(&mut self) -> &mut Vec<(PathBuf, D)> {
        &mut self.entries
    }
}

/// M14: процессный кэш открытых клавиатурных устройств LED-пробы.
/// Пустой после обнаружения (нет доступных клавиатур) остаётся «требующим
/// обнаружения» — следующий вызов повторит enumerate один раз (устройство
/// могло появиться/стать читаемым), но успешный список переиспользуется.
static CAPS_PROBE_CACHE: OnceLock<Mutex<DiscoveredDevices<Device>>> = OnceLock::new();

fn caps_probe_cache() -> &'static Mutex<DiscoveredDevices<Device>> {
    CAPS_PROBE_CACHE.get_or_init(|| Mutex::new(DiscoveredDevices::new()))
}

/// M14: обнаружение устройств LED-пробы (прежняя логика enumerate-цикла):
/// физические буквенно-клавиатурные устройства, собственное uinput исключено.
fn discover_caps_devices() -> Vec<(PathBuf, Device)> {
    let mut devices = Vec::new();
    for (path, device) in evdev::enumerate() {
        let path_string = path.display().to_string();
        let name = device.name().unwrap_or("unknown").to_string();
        if is_own_virtual_keyboard(&name, &path_string) || !is_led_query_keyboard(&device) {
            continue;
        }
        devices.push((path, device));
    }
    devices
}

/// Клавиатурное устройство для LED-запроса: буквенные клавиши A/Z/Space/
/// Enter — та же эвристика, что у демона при выборе клавиатур для захвата
/// (interactive.rs `is_keyboard_device`). Мышь/тачпад, у которых EVIOCGLED
/// просто вернул бы нули, отсекаются до запроса.
fn is_led_query_keyboard(device: &Device) -> bool {
    device
        .supported_keys()
        .map(|keys| {
            keys.contains(Key::KEY_A)
                && keys.contains(Key::KEY_Z)
                && keys.contains(Key::KEY_SPACE)
                && keys.contains(Key::KEY_ENTER)
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Keystroke helpers (copied from daemon/interactive.rs to avoid circular deps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub key: Key,
    pub shift: bool,
}

pub fn key_to_char(layout: Layout, key: Key, shift: bool, caps_lock: bool) -> Option<char> {
    KEYMAP
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.output(layout, shift, caps_lock))
}

pub fn char_to_keystroke(layout: Layout, ch: char, caps_lock: bool) -> Option<KeyStroke> {
    KEYMAP
        .iter()
        .find_map(|entry| entry.keystroke(layout.clone(), ch, caps_lock))
}

/// Whether `ch` terminates a word token: whitespace or common punctuation.
pub fn is_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | ')' | '(')
}

/// Layout-aware boundary check for a pressed key (K2, паритет Caramba).
///
/// `is_boundary` раскладко-слепа: KEY_COMMA/KEY_DOT/KEY_SEMICOLON дают в EN
/// ',' '.' ';' — символы границы, но те же физические клавиши в RU дают
/// буквы «б» «ю» «ж». Из 70077 пар парного словаря 7293 (10.4%)
/// содержат , ; . в en-поле и были недостижимы — токен резался по этим
/// символам до конвертации, включая «ж»→«;» (2149 пар).
///
/// Правило: если `char_in_token_layout` — это ровно EN-вывод одной из трёх
/// клавиш и та же клавиша в `other_layout` даёт букву («б»/«ю»/«ж» для Ru),
/// клавиша НЕ режет токен: демон допишет символ в токен, и remap_token сам
/// превратит его в букву на следующей настоящей границе. Сдвинутые варианты
/// (':' '<' '>'), прочие клавиши и все остальные символы ведут себя как
/// раньше — через [`is_boundary`].
pub fn is_boundary_key(key: Key, char_in_token_layout: char, other_layout: Layout) -> bool {
    let ambiguous_letter_key = matches!(key, Key::KEY_COMMA | Key::KEY_DOT | Key::KEY_SEMICOLON)
        && key_to_char(Layout::EnUs, key, false, false) == Some(char_in_token_layout)
        && key_to_char(other_layout, key, false, false).is_some_and(char::is_alphabetic);
    if ambiguous_letter_key {
        return false;
    }
    is_boundary(char_in_token_layout)
}

// ---------------------------------------------------------------------------
// Тест-байпас собственного uinput-устройства (T1.6 (d), паритет
// CARAMBA_ACCEPT_TEST_INPUT)
// ---------------------------------------------------------------------------

/// Тест-байпас: при env `MYSWITCHER_ACCEPT_TEST_INPUT=1` события от
/// собственного uinput-устройства принимаются наравне с физическими
/// (аналог `CARAMBA_ACCEPT_TEST_INPUT` в Caramba — байпас хука по
/// extraInfo 0x7E57). Нужен для e2e-тестов, которые заводят ввод в демон
/// через виртуальное устройство; по умолчанию собственные устройства
/// фильтруются, чтобы инъекции не зацикливались.
pub fn accept_test_input() -> bool {
    parse_test_input_flag(
        std::env::var("MYSWITCHER_ACCEPT_TEST_INPUT")
            .ok()
            .as_deref(),
    )
}

/// Чистый разбор значения флага: включено только явное `1` (после trim).
/// Отдельная функция — чтобы тесты покрывали логику без мутации
/// процессного окружения (гонки параллельных тестов).
fn parse_test_input_flag(value: Option<&str>) -> bool {
    value.map(str::trim) == Some("1")
}

/// Фильтр собственного виртуального клавиатурного устройства при
/// перечислении evdev-устройств. Без тест-байпаса пропускаются устройства
/// с именем `MySwitcher Virtual Keyboard` (инжектор демона) и устройства
/// с `/dev/uinput` в пути; с байпасом — принимаются любые.
pub fn is_own_virtual_keyboard(name: &str, path: &str) -> bool {
    is_own_device_by_marker(
        name,
        path,
        "myswitcher virtual keyboard",
        accept_test_input(),
    )
}

/// Чистое ядро фильтра: `accept_test` передаётся обёрткой из
/// [`accept_test_input`] и выносится параметром для тестируемости.
fn is_own_device_by_marker(name: &str, path: &str, self_marker: &str, accept_test: bool) -> bool {
    if accept_test {
        return false;
    }
    let lower_name = name.to_lowercase();
    let lower_path = path.to_lowercase();
    lower_name.contains(self_marker) || lower_path.contains("uinput")
}

#[derive(Debug)]
struct KeyMapEntry {
    key: Key,
    us_normal: char,
    us_shifted: char,
    ru_normal: char,
    ru_shifted: char,
}

impl KeyMapEntry {
    fn output(&self, layout: Layout, shift: bool, caps_lock: bool) -> char {
        let (normal, shifted) = match layout {
            Layout::EnUs => (self.us_normal, self.us_shifted),
            Layout::Ru => (self.ru_normal, self.ru_shifted),
            Layout::Other(_) => (self.us_normal, self.us_shifted),
        };
        // M15: cased-ность — по символу АКТИВНОЙ раскладки, а не по
        // статическому флагу клавиши: клавиши пунктуации в US ([ ] ; ' , . `)
        // несут кириллические буквы (х ъ ж э б ю ё), и CapsLock обязан
        // менять их регистр в Ru, оставаясь безопасным для пунктуации US
        // (раньше статический alpha: false игнорировал CapsLock для
        // кириллицы на этих клавишах — регистр искажался и в трекинге,
        // и в инжекте).
        if !normal.is_alphabetic() {
            return if shift { shifted } else { normal };
        }
        let effective_shift = shift ^ caps_lock;
        if effective_shift {
            shifted
        } else {
            normal
        }
    }

    fn keystroke(&self, layout: Layout, ch: char, caps_lock: bool) -> Option<KeyStroke> {
        let (normal, shifted) = match layout {
            Layout::EnUs => (self.us_normal, self.us_shifted),
            Layout::Ru => (self.ru_normal, self.ru_shifted),
            Layout::Other(_) => (self.us_normal, self.us_shifted),
        };
        // M15: тот же принцип, что в output — буквы активной раскладки решают.
        if !normal.is_alphabetic() {
            if ch == normal {
                return Some(KeyStroke {
                    key: self.key,
                    shift: false,
                });
            } else if ch == shifted {
                return Some(KeyStroke {
                    key: self.key,
                    shift: true,
                });
            }
            return None;
        }
        let effective_shift = (ch.is_uppercase()) ^ caps_lock;
        let target = if effective_shift { shifted } else { normal };
        if ch.to_lowercase().next() == Some(target.to_lowercase().next().unwrap_or('\0')) {
            Some(KeyStroke {
                key: self.key,
                shift: effective_shift,
            })
        } else {
            None
        }
    }
}

#[rustfmt::skip]
const KEYMAP: &[KeyMapEntry] = &[
    KeyMapEntry { key: Key::KEY_1, us_normal: '1', us_shifted: '!', ru_normal: '1', ru_shifted: '!' },
    KeyMapEntry { key: Key::KEY_2, us_normal: '2', us_shifted: '@', ru_normal: '2', ru_shifted: '"' },
    KeyMapEntry { key: Key::KEY_3, us_normal: '3', us_shifted: '#', ru_normal: '3', ru_shifted: '№' },
    KeyMapEntry { key: Key::KEY_4, us_normal: '4', us_shifted: '$', ru_normal: '4', ru_shifted: ';' },
    KeyMapEntry { key: Key::KEY_5, us_normal: '5', us_shifted: '%', ru_normal: '5', ru_shifted: '%' },
    KeyMapEntry { key: Key::KEY_6, us_normal: '6', us_shifted: '^', ru_normal: '6', ru_shifted: ':' },
    KeyMapEntry { key: Key::KEY_7, us_normal: '7', us_shifted: '&', ru_normal: '7', ru_shifted: '?' },
    KeyMapEntry { key: Key::KEY_8, us_normal: '8', us_shifted: '*', ru_normal: '8', ru_shifted: '*' },
    KeyMapEntry { key: Key::KEY_9, us_normal: '9', us_shifted: '(', ru_normal: '9', ru_shifted: '(' },
    KeyMapEntry { key: Key::KEY_0, us_normal: '0', us_shifted: ')', ru_normal: '0', ru_shifted: ')' },
    KeyMapEntry { key: Key::KEY_MINUS, us_normal: '-', us_shifted: '_', ru_normal: '-', ru_shifted: '_' },
    KeyMapEntry { key: Key::KEY_EQUAL, us_normal: '=', us_shifted: '+', ru_normal: '=', ru_shifted: '+' },
    KeyMapEntry { key: Key::KEY_Q, us_normal: 'q', us_shifted: 'Q', ru_normal: 'й', ru_shifted: 'Й' },
    KeyMapEntry { key: Key::KEY_W, us_normal: 'w', us_shifted: 'W', ru_normal: 'ц', ru_shifted: 'Ц' },
    KeyMapEntry { key: Key::KEY_E, us_normal: 'e', us_shifted: 'E', ru_normal: 'у', ru_shifted: 'У' },
    KeyMapEntry { key: Key::KEY_R, us_normal: 'r', us_shifted: 'R', ru_normal: 'к', ru_shifted: 'К' },
    KeyMapEntry { key: Key::KEY_T, us_normal: 't', us_shifted: 'T', ru_normal: 'е', ru_shifted: 'Е' },
    KeyMapEntry { key: Key::KEY_Y, us_normal: 'y', us_shifted: 'Y', ru_normal: 'н', ru_shifted: 'Н' },
    KeyMapEntry { key: Key::KEY_U, us_normal: 'u', us_shifted: 'U', ru_normal: 'г', ru_shifted: 'Г' },
    KeyMapEntry { key: Key::KEY_I, us_normal: 'i', us_shifted: 'I', ru_normal: 'ш', ru_shifted: 'Ш' },
    KeyMapEntry { key: Key::KEY_O, us_normal: 'o', us_shifted: 'O', ru_normal: 'щ', ru_shifted: 'Щ' },
    KeyMapEntry { key: Key::KEY_P, us_normal: 'p', us_shifted: 'P', ru_normal: 'з', ru_shifted: 'З' },
    KeyMapEntry { key: Key::KEY_LEFTBRACE, us_normal: '[', us_shifted: '{', ru_normal: 'х', ru_shifted: 'Х' },
    KeyMapEntry { key: Key::KEY_RIGHTBRACE, us_normal: ']', us_shifted: '}', ru_normal: 'ъ', ru_shifted: 'Ъ' },
    KeyMapEntry { key: Key::KEY_A, us_normal: 'a', us_shifted: 'A', ru_normal: 'ф', ru_shifted: 'Ф' },
    KeyMapEntry { key: Key::KEY_S, us_normal: 's', us_shifted: 'S', ru_normal: 'ы', ru_shifted: 'Ы' },
    KeyMapEntry { key: Key::KEY_D, us_normal: 'd', us_shifted: 'D', ru_normal: 'в', ru_shifted: 'В' },
    KeyMapEntry { key: Key::KEY_F, us_normal: 'f', us_shifted: 'F', ru_normal: 'а', ru_shifted: 'А' },
    KeyMapEntry { key: Key::KEY_G, us_normal: 'g', us_shifted: 'G', ru_normal: 'п', ru_shifted: 'П' },
    KeyMapEntry { key: Key::KEY_H, us_normal: 'h', us_shifted: 'H', ru_normal: 'р', ru_shifted: 'Р' },
    KeyMapEntry { key: Key::KEY_J, us_normal: 'j', us_shifted: 'J', ru_normal: 'о', ru_shifted: 'О' },
    KeyMapEntry { key: Key::KEY_K, us_normal: 'k', us_shifted: 'K', ru_normal: 'л', ru_shifted: 'Л' },
    KeyMapEntry { key: Key::KEY_L, us_normal: 'l', us_shifted: 'L', ru_normal: 'д', ru_shifted: 'Д' },
    KeyMapEntry { key: Key::KEY_SEMICOLON, us_normal: ';', us_shifted: ':', ru_normal: 'ж', ru_shifted: 'Ж' },
    KeyMapEntry { key: Key::KEY_APOSTROPHE, us_normal: '\'', us_shifted: '"', ru_normal: 'э', ru_shifted: 'Э' },
    KeyMapEntry { key: Key::KEY_BACKSLASH, us_normal: '\\', us_shifted: '|', ru_normal: '\\', ru_shifted: '/' },
    KeyMapEntry { key: Key::KEY_Z, us_normal: 'z', us_shifted: 'Z', ru_normal: 'я', ru_shifted: 'Я' },
    KeyMapEntry { key: Key::KEY_X, us_normal: 'x', us_shifted: 'X', ru_normal: 'ч', ru_shifted: 'Ч' },
    KeyMapEntry { key: Key::KEY_C, us_normal: 'c', us_shifted: 'C', ru_normal: 'с', ru_shifted: 'С' },
    KeyMapEntry { key: Key::KEY_V, us_normal: 'v', us_shifted: 'V', ru_normal: 'м', ru_shifted: 'М' },
    KeyMapEntry { key: Key::KEY_B, us_normal: 'b', us_shifted: 'B', ru_normal: 'и', ru_shifted: 'И' },
    KeyMapEntry { key: Key::KEY_N, us_normal: 'n', us_shifted: 'N', ru_normal: 'т', ru_shifted: 'Т' },
    KeyMapEntry { key: Key::KEY_M, us_normal: 'm', us_shifted: 'M', ru_normal: 'ь', ru_shifted: 'Ь' },
    KeyMapEntry { key: Key::KEY_COMMA, us_normal: ',', us_shifted: '<', ru_normal: 'б', ru_shifted: 'Б' },
    KeyMapEntry { key: Key::KEY_DOT, us_normal: '.', us_shifted: '>', ru_normal: 'ю', ru_shifted: 'Ю' },
    KeyMapEntry { key: Key::KEY_SLASH, us_normal: '/', us_shifted: '?', ru_normal: '.', ru_shifted: ',' },
    KeyMapEntry { key: Key::KEY_SPACE, us_normal: ' ', us_shifted: ' ', ru_normal: ' ', ru_shifted: ' ' },
    KeyMapEntry { key: Key::KEY_GRAVE, us_normal: '`', us_shifted: '~', ru_normal: 'ё', ru_shifted: 'Ё' },
    KeyMapEntry { key: Key::KEY_TAB, us_normal: '\t', us_shifted: '\t', ru_normal: '\t', ru_shifted: '\t' },
    KeyMapEntry { key: Key::KEY_ENTER, us_normal: '\n', us_shifted: '\n', ru_normal: '\n', ru_shifted: '\n' },
];

#[cfg(test)]
mod tests {
    use super::*;

    /// H7: инжектор с ломким кликом — press/release работают, click падает
    /// после `fail_after` успешных. Фиксирует все emitted события, чтобы
    /// тесты проверяли освобождение модификаторов при сбое.
    struct FailingClickInjector {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        clicks_before_failure: std::cell::Cell<usize>,
    }

    impl FailingClickInjector {
        fn new(fail_after: usize) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let injector = Self {
                events: std::sync::Arc::clone(&events),
                clicks_before_failure: std::cell::Cell::new(fail_after),
            };
            (injector, events)
        }

        fn record(&self, event: &str) {
            self.events.lock().expect("events lock").push(event.to_string());
        }
    }

    impl Injector for FailingClickInjector {
        fn emit_key_press(&mut self, key: Key) -> Result<()> {
            self.record(&format!("press:{:?}", key));
            Ok(())
        }
        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.record(&format!("release:{:?}", key));
            Ok(())
        }
        fn emit_key_click(&mut self, key: Key) -> Result<()> {
            let left = self.clicks_before_failure.get();
            if left == 0 {
                anyhow::bail!("click device died");
            }
            self.clicks_before_failure.set(left - 1);
            self.record(&format!("click:{:?}", key));
            Ok(())
        }
        fn backend_name(&self) -> &'static str {
            "failing-click-test"
        }
    }

    #[test]
    fn caps_lock_acts_on_cyrillic_punctuation_keys_by_layout_character() {
        // M15: клавиши пунктуации в US ([ ] ; ' , . `) несут кириллические
        // буквы (х ъ ж э б ю ё) — cased-ность решается символом активной
        // раскладки, а не статическим флагом клавиши. С CapsLock х→Х,
        // ж→Ж, ё→Ё; в US те же клавиши остаются пунктуацией.
        let find = |layout: Layout, ch: char, caps: bool| -> Option<KeyStroke> {
            KEYMAP
                .iter()
                .find_map(|entry| entry.keystroke(layout.clone(), ch, caps))
        };
        for (ch, shifted_ch) in [('х', 'Х'), ('ъ', 'Ъ'), ('ж', 'Ж'), ('э', 'Э'), ('б', 'Б'), ('ю', 'Ю'), ('ё', 'Ё')] {
            let without_caps = find(Layout::Ru, shifted_ch, false)
                .unwrap_or_else(|| panic!("keystroke for {shifted_ch} without caps must exist"));
            assert!(without_caps.shift, "{shifted_ch} without caps must need shift");
            let with_caps = find(Layout::Ru, shifted_ch, true)
                .unwrap_or_else(|| panic!("keystroke for {shifted_ch} with caps must exist"));
            assert!(!with_caps.shift, "CapsLock must absorb shift for {shifted_ch}");
            let lowercase = find(Layout::Ru, ch, true)
                .unwrap_or_else(|| panic!("keystroke for {ch} with caps must exist"));
            assert!(lowercase.shift, "CapsLock+key must yield uppercase {shifted_ch} for {ch}");
        }
        // Пунктуация US не влияет на CapsLock (символ не буква).
        let us = find(Layout::EnUs, '[', true).expect("us bracket must exist");
        assert!(!us.shift, "US punctuation must ignore caps_lock");
    }

    #[derive(Default)]
    struct FailingPressInjector {
        events: Vec<String>,
    }

    impl Injector for FailingPressInjector {
        fn emit_key_press(&mut self, key: Key) -> Result<()> {
            self.events.push(format!("press:{:?}", key));
            anyhow::bail!("press device died")
        }

        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.events.push(format!("release:{:?}", key));
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "failing-press-test"
        }
    }

    #[test]
    fn emit_failures_surface_errors_and_release_modifiers() {
        // H7: сбой клика НЕ должен оставлять Shift зажатым — release идёт
        // при любом исходе, ошибка клика пробрасывается.
        {
            let (mut injector, events) = FailingClickInjector::new(0);
            let result = injector.emit_char(Layout::Ru, 'А', false);
            assert!(result.is_err(), "click failure must surface");
            let events = events.lock().expect("events lock");
            assert!(
                events.contains(&format!("release:{:?}", Key::KEY_LEFTSHIFT)),
                "shift must be released even when the click fails: {events:?}"
            );
            assert_eq!(events.first().map(String::as_str), Some("press:KEY_LEFTSHIFT"));
        }

        // H7: сдвиговой символ в середине пачки — после сбоя его клика
        // Shift всё равно отпущен; ошибка пробрасывается.
        {
            let (mut injector, events) = FailingClickInjector::new(1); // первый клик ок, второй падает
            let keys = vec![
                KeyStroke {
                    key: Key::KEY_A,
                    shift: false,
                },
                KeyStroke {
                    key: Key::KEY_B,
                    shift: true,
                },
            ];
            let result = injector.emit_keystrokes(&keys);
            assert!(result.is_err(), "click failure must surface");
            let events = events.lock().expect("events lock");
            let shift_presses = events
                .iter()
                .filter(|e| **e == format!("press:{}", "KEY_LEFTSHIFT"))
                .count();
            let shift_releases = events
                .iter()
                .filter(|e| **e == format!("release:{}", "KEY_LEFTSHIFT"))
                .count();
            assert_eq!(shift_presses, shift_releases, "no stuck shift: {events:?}");
        }

        // H7: сбой клика V не должен оставлять Ctrl зажатым.
        {
            let (mut injector, events) = FailingClickInjector::new(0);
            let result = injector.emit_ctrl_v();
            assert!(result.is_err(), "click failure must surface");
            let events = events.lock().expect("events lock");
            assert!(
                events.contains(&format!("release:{:?}", Key::KEY_LEFTCTRL)),
                "ctrl must be released even when the V click fails: {events:?}"
            );
        }

        // Q15a: ошибка press не пропускает release; наверх уходит ошибка press.
        {
            let mut injector = FailingPressInjector::default();
            let result = injector.emit_key_click(Key::KEY_A);
            let error = result.expect_err("press failure must surface");
            assert!(
                error.to_string().contains("press device died"),
                "press error must be primary: {error:#}"
            );
            assert_eq!(
                injector.events,
                vec![
                    format!("press:{:?}", Key::KEY_A),
                    format!("release:{:?}", Key::KEY_A),
                ]
            );
        }
    }

    #[test]
    fn evdev_button_to_platform_maps_mouse_button_clicks() {
        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        assert_eq!(
            evdev_button_to_platform(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );

        let release = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 0);
        assert_eq!(
            evdev_button_to_platform(&release),
            Some(PlatformInputEvent::MouseRelease {
                button: MouseButton::Right
            })
        );

        let middle = InputEvent::new(EventType::KEY, Key::BTN_MIDDLE.code(), 1);
        assert_eq!(
            evdev_button_to_platform(&middle),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Middle
            })
        );
    }

    #[test]
    fn evdev_button_to_platform_ignores_non_click_input() {
        // Wheel and side buttons are not clicks.
        for code in [
            Key::BTN_SIDE.code(),
            Key::BTN_EXTRA.code(),
            Key::BTN_FORWARD.code(),
        ] {
            let event = InputEvent::new(EventType::KEY, code, 1);
            assert_eq!(evdev_button_to_platform(&event), None);
        }
        // Motion and wheel are REL events, not keys.
        let wheel = InputEvent::new(EventType::RELATIVE, 8, 1); // REL_WHEEL
        assert_eq!(evdev_button_to_platform(&wheel), None);
        // Keyboard keys belong to the keyboard path.
        let key = InputEvent::new(EventType::KEY, Key::KEY_A.code(), 1);
        assert_eq!(evdev_button_to_platform(&key), None);
        // Unknown value (e.g. synthesized repeat) is ignored.
        let repeat = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 2);
        assert_eq!(evdev_button_to_platform(&repeat), None);
    }

    #[test]
    fn mouse_drag_tracker_matrix() {
        // D25: вторая кнопка не затирает первую, отпускание первой не
        // сбрасывает вторую; motion атрибутируется первой зажатой кнопке.
        {
            let mut tracker = MouseDragTracker::new();
            let press_left = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
            let press_right = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 1);
            let release_left = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);
            let release_right = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 0);
            let motion = InputEvent::new(EventType::RELATIVE, 0, 5);

            assert_eq!(
                tracker.map(&press_left),
                Some(PlatformInputEvent::MousePress {
                    button: MouseButton::Left
                })
            );
            assert_eq!(
                tracker.map(&press_right),
                Some(PlatformInputEvent::MousePress {
                    button: MouseButton::Right
                })
            );
            assert_eq!(
                tracker.map(&motion),
                Some(PlatformInputEvent::MouseDragMotion {
                    button: MouseButton::Left
                })
            );
            assert_eq!(
                tracker.map(&release_left),
                Some(PlatformInputEvent::MouseRelease {
                    button: MouseButton::Left
                })
            );
            // Правая всё ещё зажата — motion переключается на неё.
            assert_eq!(
                tracker.map(&motion),
                Some(PlatformInputEvent::MouseDragMotion {
                    button: MouseButton::Right
                })
            );
            assert_eq!(
                tracker.map(&release_right),
                Some(PlatformInputEvent::MouseRelease {
                    button: MouseButton::Right
                })
            );
            assert_eq!(tracker.map(&motion), None);
        }

        // X5 (a): press + motion (REL_X) + release — три события по порядку.
        {
            let mut tracker = MouseDragTracker::new();
            let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
            let motion = InputEvent::new(EventType::RELATIVE, 0, 5); // REL_X
            let motion_y = InputEvent::new(EventType::RELATIVE, 1, -3); // REL_Y
            let release = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);

            assert_eq!(
                tracker.map(&press),
                Some(PlatformInputEvent::MousePress {
                    button: MouseButton::Left
                })
            );
            assert_eq!(
                tracker.map(&motion),
                Some(PlatformInputEvent::MouseDragMotion {
                    button: MouseButton::Left
                })
            );
            assert_eq!(
                tracker.map(&motion_y),
                Some(PlatformInputEvent::MouseDragMotion {
                    button: MouseButton::Left
                })
            );
            assert_eq!(
                tracker.map(&release),
                Some(PlatformInputEvent::MouseRelease {
                    button: MouseButton::Left
                })
            );
        }

        // X5 (b): idle motion никогда не производится.
        {
            let mut tracker = MouseDragTracker::new();
            let motion_x = InputEvent::new(EventType::RELATIVE, 0, 5);
            let motion_y = InputEvent::new(EventType::RELATIVE, 1, 5);
            assert_eq!(tracker.map(&motion_x), None);
            assert_eq!(tracker.map(&motion_y), None);
        }

        // X5 (c): колесо, боковые кнопки и клавиатурные клавиши — None,
        // и кнопка не «зажимается» от них.
        {
            let mut tracker = MouseDragTracker::new();
            for code in [
                Key::BTN_SIDE.code(),
                Key::BTN_EXTRA.code(),
                Key::BTN_FORWARD.code(),
                Key::KEY_A.code(),
            ] {
                let event = InputEvent::new(EventType::KEY, code, 1);
                assert_eq!(tracker.map(&event), None, "code {code}");
            }
            let wheel = InputEvent::new(EventType::RELATIVE, 8, 1); // REL_WHEEL
            assert_eq!(tracker.map(&wheel), None);
            // После «нажатий» выше motion по-прежнему idle.
            let motion = InputEvent::new(EventType::RELATIVE, 0, 1);
            assert_eq!(tracker.map(&motion), None);
            // Колесо при зажатой кнопке — тоже не drag (только REL_X/REL_Y).
            let press = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 1);
            assert!(tracker.map(&press).is_some());
            assert_eq!(tracker.map(&wheel), None);
        }

        // X5 (d): отпускание забывает кнопку — motion снова idle.
        {
            let mut tracker = MouseDragTracker::new();
            let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
            let release = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);
            let motion = InputEvent::new(EventType::RELATIVE, 0, 5);

            assert!(tracker.map(&press).is_some());
            assert!(tracker.map(&motion).is_some());
            assert!(tracker.map(&release).is_some());
            assert_eq!(tracker.map(&motion), None);
        }
    }

    #[test]
    fn touchpad_abs_drag_motion_with_held_button() {
        let mut tracker = MouseDragTracker::new();
        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        let release = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);
        let abs_mt_x = |v| InputEvent::new(EventType::ABSOLUTE, 53, v); // ABS_MT_POSITION_X
        let abs_mt_y = |v| InputEvent::new(EventType::ABSOLUTE, 54, v); // ABS_MT_POSITION_Y
        let abs_x = |v| InputEvent::new(EventType::ABSOLUTE, 0, v); // ABS_X
        let abs_y = |v| InputEvent::new(EventType::ABSOLUTE, 1, v); // ABS_Y
        let left_drag = Some(PlatformInputEvent::MouseDragMotion {
            button: MouseButton::Left,
        });

        assert_eq!(
            tracker.map(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );
        // Первичный снимок координат после нажатия — только база.
        assert_eq!(tracker.map(&abs_mt_x(1000)), None);
        assert_eq!(tracker.map(&abs_mt_y(2000)), None);
        // Небольшое смещение ниже порога движения не даёт.
        let half = TOUCH_ABS_DRAG_THRESHOLD / 2;
        assert_eq!(tracker.map(&abs_mt_x(1000 + half)), None);
        assert_eq!(tracker.map(&abs_mt_x(1000 + half - 1)), None);
        // Пересечение порога накопленным движением — drag.
        let crossing = 1000 + half - 1 + (TOUCH_ABS_DRAG_THRESHOLD - half + 1);
        assert_eq!(tracker.map(&abs_mt_x(crossing)), left_drag);
        // После пересечения порога каждое дальнейшее ABS-событие — drag.
        assert_eq!(tracker.map(&abs_mt_y(2001)), left_drag);
        assert_eq!(tracker.map(&abs_mt_x(crossing + 5)), left_drag);
        // ABS_X/ABS_Y (не MT) обрабатываются так же.
        assert_eq!(tracker.map(&abs_x(100)), left_drag);
        assert_eq!(tracker.map(&abs_y(200)), left_drag);

        // Смена атрибутированной кнопки сбрасывает накопление и базу.
        let press_right = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 1);
        assert_eq!(
            tracker.map(&press_right),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Right
            })
        );
        // Пока Left всё ещё зажата, первая кнопка — Left.
        assert_eq!(tracker.map(&abs_mt_x(500)), left_drag);
        assert_eq!(
            tracker.map(&release),
            Some(PlatformInputEvent::MouseRelease {
                button: MouseButton::Left
            })
        );
        let right_drag = Some(PlatformInputEvent::MouseDragMotion {
            button: MouseButton::Right,
        });
        // После смены кнопки первый отсчёт — новая база, jitter ниже порога молчит.
        assert_eq!(tracker.map(&abs_mt_x(3600)), None);
        assert_eq!(tracker.map(&abs_mt_x(3600 + TOUCH_ABS_DRAG_THRESHOLD - 1)), None);
        assert_eq!(tracker.map(&abs_mt_x(3600 + TOUCH_ABS_DRAG_THRESHOLD)), right_drag);
        let release_right = InputEvent::new(EventType::KEY, Key::BTN_RIGHT.code(), 0);
        assert_eq!(
            tracker.map(&release_right),
            Some(PlatformInputEvent::MouseRelease {
                button: MouseButton::Right
            })
        );
        // После отпускания всех кнопок ABS — None.
        assert_eq!(tracker.map(&abs_mt_x(4000)), None);
    }

    #[test]
    fn touchpad_abs_jitter_below_threshold_is_ignored() {
        let mut tracker = MouseDragTracker::new();
        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        let abs_x = |v| InputEvent::new(EventType::ABSOLUTE, 53, v);
        let abs_y = |v| InputEvent::new(EventType::ABSOLUTE, 54, v);

        assert_eq!(
            tracker.map(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );
        // База по обеим осям.
        assert_eq!(tracker.map(&abs_x(1000)), None);
        assert_eq!(tracker.map(&abs_y(1000)), None);
        // Суммарная абсолютная дельта (10+10+10+10+9 = 49) строго ниже
        // порога 50 — drag не производится.
        assert_eq!(tracker.map(&abs_x(1010)), None);
        assert_eq!(tracker.map(&abs_y(990)), None);
        assert_eq!(tracker.map(&abs_x(1000)), None);
        assert_eq!(tracker.map(&abs_y(980)), None);
        assert_eq!(tracker.map(&abs_x(1009)), None);
        // Повтор координаты ничего не добавляет.
        assert_eq!(tracker.map(&abs_x(1009)), None);
        // Ещё один шаг на единицу пересекает порог (49 + 1 = 50).
        let left_drag = Some(PlatformInputEvent::MouseDragMotion {
            button: MouseButton::Left,
        });
        assert_eq!(tracker.map(&abs_x(1008)), left_drag);
    }

    #[test]
    fn touchpad_abs_motion_without_button_is_none() {
        let mut tracker = MouseDragTracker::new();
        let abs_x = |v| InputEvent::new(EventType::ABSOLUTE, 0, v);
        let abs_y = |v| InputEvent::new(EventType::ABSOLUTE, 1, v);
        let abs_mt_x = |v| InputEvent::new(EventType::ABSOLUTE, 53, v);
        let abs_mt_y = |v| InputEvent::new(EventType::ABSOLUTE, 54, v);

        // Без зажатой кнопки любые ABS-события молчат, даже большие смещения.
        for event in [
            abs_x(100),
            abs_x(5000),
            abs_y(200),
            abs_mt_x(300),
            abs_mt_x(9000),
            abs_mt_y(400),
        ] {
            assert_eq!(tracker.map(&event), None);
        }

        // После отпускания кнопки ABS-движение снова молчит.
        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        let release = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);
        assert!(tracker.map(&press).is_some());
        assert_eq!(tracker.map(&abs_mt_x(100)), None);
        assert_eq!(tracker.map(&abs_mt_x(100 + TOUCH_ABS_DRAG_THRESHOLD)), Some(PlatformInputEvent::MouseDragMotion { button: MouseButton::Left }));
        assert!(tracker.map(&release).is_some());
        assert_eq!(tracker.map(&abs_mt_x(500)), None);
    }

    #[test]
    fn touchpad_multitouch_scroll_suppresses_abs_drag() {
        let mut tracker = MouseDragTracker::new();
        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        let abs_mt_x = |v| InputEvent::new(EventType::ABSOLUTE, 53, v);
        let abs_mt_y = |v| InputEvent::new(EventType::ABSOLUTE, 54, v);
        let left_drag = Some(PlatformInputEvent::MouseDragMotion {
            button: MouseButton::Left,
        });

        assert_eq!(
            tracker.map(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );
        // Начинаем обычный drag, чтобы убедиться, что подавление включается
        // посреди уже вооружённого трекера.
        assert_eq!(tracker.map(&abs_mt_x(1000)), None);
        assert_eq!(tracker.map(&abs_mt_x(1000 + TOUCH_ABS_DRAG_THRESHOLD)), left_drag);

        // Два пальца: скролл подавляет ABS-drag и сбрасывает базу.
        let double_press = InputEvent::new(EventType::KEY, Key::BTN_TOOL_DOUBLETAP.code(), 1);
        let double_release = InputEvent::new(EventType::KEY, Key::BTN_TOOL_DOUBLETAP.code(), 0);
        assert_eq!(tracker.map(&double_press), None);
        assert_eq!(tracker.map(&abs_mt_x(3000)), None);
        assert_eq!(tracker.map(&abs_mt_y(3000)), None);
        assert_eq!(tracker.map(&abs_mt_x(3500)), None);

        // Три пальца накладываются поверх двух: отпускание DoubleTap не
        // снимает подавление, пока активен TripleTap.
        let triple_press = InputEvent::new(EventType::KEY, Key::BTN_TOOL_TRIPLETAP.code(), 1);
        let triple_release = InputEvent::new(EventType::KEY, Key::BTN_TOOL_TRIPLETAP.code(), 0);
        assert_eq!(tracker.map(&triple_press), None);
        assert_eq!(tracker.map(&double_release), None);
        assert_eq!(tracker.map(&abs_mt_x(4000)), None);

        // Quad/Quint тоже учитываются в маске.
        let quad_press = InputEvent::new(EventType::KEY, Key::BTN_TOOL_QUADTAP.code(), 1);
        let quint_press = InputEvent::new(EventType::KEY, Key::BTN_TOOL_QUINTTAP.code(), 1);
        assert_eq!(tracker.map(&quad_press), None);
        assert_eq!(tracker.map(&triple_release), None);
        assert_eq!(tracker.map(&abs_mt_x(5000)), None);
        assert_eq!(tracker.map(&quint_press), None);
        assert_eq!(tracker.map(&abs_mt_y(5000)), None);
        assert_eq!(
            tracker.map(&InputEvent::new(EventType::KEY, Key::BTN_TOOL_QUADTAP.code(), 0)),
            None
        );
        assert_eq!(
            tracker.map(&InputEvent::new(EventType::KEY, Key::BTN_TOOL_QUINTTAP.code(), 0)),
            None
        );
        // Маска снова пуста: первый ABS-отсчёт — новая база, затем реальный drag.
        assert_eq!(tracker.map(&abs_mt_x(6000)), None);
        assert_eq!(tracker.map(&abs_mt_y(6000)), None);
        assert_eq!(tracker.map(&abs_mt_x(6000 + TOUCH_ABS_DRAG_THRESHOLD - 1)), None);
        assert_eq!(tracker.map(&abs_mt_x(6000 + TOUCH_ABS_DRAG_THRESHOLD)), left_drag);

        // value=2 не включает мультитач-маску (игнорируется).
        let repeat_tool = InputEvent::new(EventType::KEY, Key::BTN_TOOL_DOUBLETAP.code(), 2);
        assert_eq!(tracker.map(&repeat_tool), None);
        assert_eq!(tracker.map(&abs_mt_x(7000)), left_drag);
    }

    #[test]
    fn shared_button_press_on_other_node_enables_abs_and_rel_drag() {
        // Сплит-узлы тачпада: BTN_LEFT приходит с одного evdev-узла
        // (event4, кнопки + REL), ABS-движение — с другого (event5,
        // ABS_X/Y + ABS_MT_POSITION_X/Y). Общая маска кнопок делает drag
        // видимым на обоих трекерах.
        let shared = SharedMouseButtons::new();
        let mut mouse = MouseDragTracker::with_shared_buttons(shared.clone());
        let mut touchpad = MouseDragTracker::with_shared_buttons(shared);

        let press = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 1);
        let release = InputEvent::new(EventType::KEY, Key::BTN_LEFT.code(), 0);
        let rel_x = InputEvent::new(EventType::RELATIVE, 0, 5); // REL_X
        let abs_mt_x = |v| InputEvent::new(EventType::ABSOLUTE, 53, v); // ABS_MT_POSITION_X
        let abs_mt_y = |v| InputEvent::new(EventType::ABSOLUTE, 54, v); // ABS_MT_POSITION_Y
        let left_drag = Some(PlatformInputEvent::MouseDragMotion {
            button: MouseButton::Left,
        });

        // Без нажатой кнопки ни один трекер не производит motion.
        assert_eq!(touchpad.map(&abs_mt_x(1000)), None);
        assert_eq!(touchpad.map(&abs_mt_y(2000)), None);
        assert_eq!(mouse.map(&rel_x), None);

        assert_eq!(
            mouse.map(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );
        // ABS-движение на другом узле: первичная база, затем порог.
        assert_eq!(touchpad.map(&abs_mt_x(1000)), None);
        assert_eq!(touchpad.map(&abs_mt_y(2000)), None);
        assert_eq!(
            touchpad.map(&abs_mt_x(1000 + TOUCH_ABS_DRAG_THRESHOLD)),
            left_drag
        );
        // REL-движение на узле кнопки видит её зажатой.
        assert_eq!(mouse.map(&rel_x), left_drag);

        assert_eq!(
            mouse.map(&release),
            Some(PlatformInputEvent::MouseRelease {
                button: MouseButton::Left
            })
        );
        // После отпускания оба трекера снова молчат.
        assert_eq!(touchpad.map(&abs_mt_x(5000)), None);
        assert_eq!(mouse.map(&rel_x), None);

        // Второй drag после release на парном узле не должен
        // начинаться сразу вооружённым со старой ABS-базой: первый ABS-отсчёт
        // нового жеста — снова только база.
        assert_eq!(
            mouse.map(&press),
            Some(PlatformInputEvent::MousePress {
                button: MouseButton::Left
            })
        );
        assert_eq!(
            touchpad.map(&abs_mt_x(7000)),
            None,
            "первый ABS нового drag — база, не немедленный MouseDragMotion"
        );
        assert_eq!(touchpad.map(&abs_mt_y(3000)), None);
        assert_eq!(
            touchpad.map(&abs_mt_x(7000 + TOUCH_ABS_DRAG_THRESHOLD)),
            left_drag
        );
        assert_eq!(
            mouse.map(&release),
            Some(PlatformInputEvent::MouseRelease {
                button: MouseButton::Left
            })
        );
    }

    #[test]
    fn x11_button_to_mouse_maps_only_physical_buttons() {
        assert_eq!(x11_button_to_mouse(1), Some(MouseButton::Left));
        assert_eq!(x11_button_to_mouse(2), Some(MouseButton::Middle));
        assert_eq!(x11_button_to_mouse(3), Some(MouseButton::Right));
        // Wheel (4/5) and anything else is ignored.
        assert_eq!(x11_button_to_mouse(0), None);
        assert_eq!(x11_button_to_mouse(4), None);
        assert_eq!(x11_button_to_mouse(5), None);
        assert_eq!(x11_button_to_mouse(9), None);
    }

    #[test]
    fn mouse_events_are_not_press_phase_keystrokes() {
        let press = PlatformInputEvent::MousePress {
            button: MouseButton::Left,
        };
        let release = PlatformInputEvent::MouseRelease {
            button: MouseButton::Left,
        };
        assert!(!press.is_press());
        assert!(!release.is_press());
        assert!(!release.is_release());
        assert_eq!(press.key(), None);
    }

    // --- Тест-байпас собственного uinput-устройства (T1.6 (d)) -------------

    #[test]
    fn parse_test_input_flag_accepts_only_explicit_one() {
        assert!(!parse_test_input_flag(None), "env не задана — байпаса нет");
        assert!(parse_test_input_flag(Some("1")));
        assert!(!parse_test_input_flag(Some("0")));
        assert!(!parse_test_input_flag(Some("")));
        assert!(!parse_test_input_flag(Some("on")));
        assert!(!parse_test_input_flag(Some("10")), "только явная единица");
        assert!(parse_test_input_flag(Some(" 1 ")), "пробелы игнорируются");
    }

    #[test]
    fn own_virtual_device_is_filtered_without_test_bypass() {
        // Собственное устройство демона — по имени инжектора...
        assert!(is_own_device_by_marker(
            "MySwitcher Virtual Keyboard",
            "/dev/input/event12",
            "myswitcher virtual keyboard",
            false
        ));
        // ...и по пути /dev/uinput.
        assert!(is_own_device_by_marker(
            "whatever",
            "/dev/uinput",
            "myswitcher virtual keyboard",
            false
        ));
        // Чужие устройства проходят фильтр.
        assert!(!is_own_device_by_marker(
            "AT Translated Set 2 keyboard",
            "/dev/input/event3",
            "myswitcher virtual keyboard",
            false
        ));
    }

    #[test]
    fn test_bypass_admits_own_virtual_device() {
        // MYSWITCHER_ACCEPT_TEST_INPUT=1: собственное устройство принимается
        // наравне с физическими — e2e-тесты заводят ввод через него.
        assert!(!is_own_device_by_marker(
            "MySwitcher Virtual Keyboard",
            "/dev/input/event12",
            "myswitcher virtual keyboard",
            true
        ));
        assert!(!is_own_device_by_marker(
            "whatever",
            "/dev/uinput",
            "myswitcher virtual keyboard",
            true
        ));
    }

    // --- K2: граница по клавише (is_boundary_key) ---------------------------

    #[test]
    fn boundary_key_matrix() {
        // «абажур» в EN — клавиши ',','.',...: KEY_COMMA даёт ',', но в RU это
        // «б» — токен не режется (4423 пары с ',' от «б»).
        assert!(!is_boundary_key(Key::KEY_COMMA, ',', Layout::Ru));
        // «ю» — KEY_DOT (721 пара с '.'), «ж» — KEY_SEMICOLON (2149 пар с ';').
        assert!(!is_boundary_key(Key::KEY_DOT, '.', Layout::Ru));
        assert!(!is_boundary_key(Key::KEY_SEMICOLON, ';', Layout::Ru));

        // Пробел/Enter — границы при любой паре раскладок.
        assert!(is_boundary_key(Key::KEY_SPACE, ' ', Layout::Ru));
        assert!(is_boundary_key(Key::KEY_SPACE, ' ', Layout::EnUs));
        assert!(is_boundary_key(Key::KEY_ENTER, '\n', Layout::Ru));
        // Буквенные клавиши не в тройке — старое поведение.
        assert!(!is_boundary_key(Key::KEY_A, 'a', Layout::Ru));

        // В RU-токене символ «б» — уже буква: старый is_boundary и так даёт
        // false, а EN-вывод ',' — не буква, исключение не срабатывает.
        assert!(!is_boundary_key(Key::KEY_COMMA, 'б', Layout::EnUs));
        assert!(!is_boundary_key(Key::KEY_DOT, 'ю', Layout::EnUs));
        assert!(!is_boundary_key(Key::KEY_SEMICOLON, 'ж', Layout::EnUs));

        // Сдвинутые варианты ведут себя как раньше (старое поведение для
        // прочих символов не изменилось): ':' был и остаётся границей,
        // '<' '>' в набор is_boundary никогда не входили. Исключение
        // привязано к EN-выводу клавиши без shift.
        assert!(is_boundary_key(Key::KEY_SEMICOLON, ':', Layout::Ru));
        assert!(!is_boundary_key(Key::KEY_COMMA, '<', Layout::Ru));
        assert!(!is_boundary_key(Key::KEY_DOT, '>', Layout::Ru));
        // Несоответствие символа клавише: ';' не EN-вывод KEY_COMMA.
        assert!(is_boundary_key(Key::KEY_COMMA, ';', Layout::Ru));
        // ';'-символ от другой клавиши (Shift+4 в RU) — граница.
        assert!(is_boundary_key(Key::KEY_4, ';', Layout::Ru));
        // Другая раскладка тоже EN (или Other → us-вывод): ',' там не буква.
        assert!(is_boundary_key(Key::KEY_COMMA, ',', Layout::EnUs));
        assert!(is_boundary_key(
            Key::KEY_DOT,
            '.',
            Layout::Other("de".into())
        ));
        // Прочая пунктуация старого набора — границы.
        assert!(is_boundary_key(Key::KEY_1, '!', Layout::Ru));
        assert!(is_boundary_key(Key::KEY_9, '(', Layout::Ru));
    }

    // --- K6 (c): пачка кликов одной клавишей --------------------------------

    #[test]
    fn key_click_batch_events_interleave_press_release_in_order() {
        // Батч стирания: `count` пар press/release подряд одной клавишей —
        // порядок ровно такой, как у последовательных emit_key_click.
        let events = key_click_batch_events(Key::KEY_BACKSPACE, 3);
        assert_eq!(events.len(), 6);
        for (index, event) in events.iter().enumerate() {
            let expected_value = if index % 2 == 0 { 1 } else { 0 };
            assert_eq!(event.event_type(), EventType::KEY);
            assert_eq!(event.code(), Key::KEY_BACKSPACE.code());
            assert_eq!(event.value(), expected_value, "event #{index}");
        }
    }

    #[test]
    fn key_click_batch_events_empty_for_zero_count() {
        // count == 0 — пустой батч: вызывающий код и так не зовёт его, но
        // контракт функции обязан не порождать лишнего SYN_REPORT.
        assert!(key_click_batch_events(Key::KEY_BACKSPACE, 0).is_empty());
        assert!(key_click_batch_events(Key::KEY_BACKSPACE, 1).len() == 2);
    }

    // --- K11 (a): пачка кейстроков перенабора --------------------------------

    #[test]
    fn keystroke_batch_events_interleave_shift_and_key_press_release_in_order() {
        // Батч перенабора «Пр » (RU): 'П' — Shift+KEY_G, 'р' — KEY_H,
        // граница ' ' — KEY_SPACE. Для каждого кейстрока — shift-press (если
        // нужен), key press, key release, shift-release; порядок ровно как у
        // посимвольного emit_char-цикла, только без пауз.
        let keys = [
            KeyStroke {
                key: Key::KEY_G,
                shift: true,
            },
            KeyStroke {
                key: Key::KEY_H,
                shift: false,
            },
            KeyStroke {
                key: Key::KEY_SPACE,
                shift: false,
            },
        ];
        let events = keystroke_batch_events(&keys);
        let pairs: Vec<(u16, i32)> = events
            .iter()
            .map(|event| (event.code(), event.value()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (Key::KEY_LEFTSHIFT.code(), 1),
                (Key::KEY_G.code(), 1),
                (Key::KEY_G.code(), 0),
                (Key::KEY_LEFTSHIFT.code(), 0),
                (Key::KEY_H.code(), 1),
                (Key::KEY_H.code(), 0),
                (Key::KEY_SPACE.code(), 1),
                (Key::KEY_SPACE.code(), 0),
            ],
            "exact press/release order with shift flags of the retype batch"
        );
        assert!(events.iter().all(|event| event.event_type() == EventType::KEY));
    }

    #[test]
    fn keystroke_batch_events_empty_for_no_keystrokes() {
        // Пустая пачка — пустой write: контракт функции обязан не порождать
        // лишнего SYN_REPORT (replace_last_token с пустым хвостом).
        assert!(keystroke_batch_events(&[]).is_empty());
    }

    // --- K12a: тап Ctrl+V paste-пути ----------------------------------------

    #[test]
    fn ctrl_v_batch_events_holds_control_around_v_click() {
        // Батч вставки: CTRL down → V press → V release → CTRL up — CTRL
        // удерживается между нажатием и отпусканием V (иначе приложение
        // получит два независимых тапа вместо Ctrl+V).
        let events = ctrl_v_batch_events();
        let pairs: Vec<(u16, i32)> = events
            .iter()
            .map(|event| (event.code(), event.value()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (Key::KEY_LEFTCTRL.code(), 1),
                (Key::KEY_V.code(), 1),
                (Key::KEY_V.code(), 0),
                (Key::KEY_LEFTCTRL.code(), 0),
            ],
            "exact Ctrl+V batch order: ctrl down, V press/release, ctrl up"
        );
        assert!(events.iter().all(|event| event.event_type() == EventType::KEY));
    }

    #[test]
    fn ctrl_v_release_events_release_v_then_control() {
        let events = ctrl_v_release_events();
        let pairs: Vec<(u16, i32)> = events
            .iter()
            .map(|event| (event.code(), event.value()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (Key::KEY_V.code(), 0),
                (Key::KEY_LEFTCTRL.code(), 0),
            ],
            "defensive release must clear V before CTRL"
        );
        assert!(events.iter().all(|event| event.event_type() == EventType::KEY));
    }

    #[test]
    fn default_emit_ctrl_v_presses_control_clicks_v_releases_control() {
        // Дефолт emit_ctrl_v: press CTRL → click V → release CTRL — ровно
        // порядок батча ctrl_v_batch_events (паритет для X11TestInjector).
        let mut injector = PressReleaseRecorder::default();
        injector.emit_ctrl_v().expect("emit_ctrl_v must not fail");
        assert_eq!(
            injector.events,
            vec![
                (Key::KEY_LEFTCTRL.code(), 1),
                (Key::KEY_V.code(), 1),
                (Key::KEY_V.code(), 0),
                (Key::KEY_LEFTCTRL.code(), 0),
            ],
        );
    }

    /// Мок без переопределений: записи (код, значение) press/release — для
    /// проверки дефолтной посимвольной реализации emit_keystrokes (её
    /// наследует X11TestInjector).
    #[derive(Default)]
    struct PressReleaseRecorder {
        events: Vec<(u16, i32)>,
    }

    impl Injector for PressReleaseRecorder {
        fn emit_key_press(&mut self, key: Key) -> Result<()> {
            self.events.push((key.code(), 1));
            Ok(())
        }

        fn emit_key_release(&mut self, key: Key) -> Result<()> {
            self.events.push((key.code(), 0));
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "press-release-recorder"
        }
    }

    #[test]
    fn default_emit_keystrokes_repeats_emit_char_event_order() {
        // Дефолт emit_keystrokes: посимвольный цикл shift-press → click →
        // shift-release — ровно порядок событий emit_char (паритет для
        // X11TestInjector), включая межсимвольные shift release/press
        // между последовательными сдвинутыми символами.
        let mut via_char = PressReleaseRecorder::default();
        for ch in "Пр".chars() {
            via_char
                .emit_char(Layout::Ru, ch, false)
                .expect("emit_char must handle RU letters");
        }
        let mut via_batch = PressReleaseRecorder::default();
        via_batch
            .emit_keystrokes(&[
                KeyStroke {
                    key: Key::KEY_G,
                    shift: true,
                },
                KeyStroke {
                    key: Key::KEY_H,
                    shift: false,
                },
            ])
            .expect("emit_keystrokes must handle the batch");
        assert_eq!(via_batch.events, via_char.events);
        assert_eq!(
            via_batch.events,
            vec![
                (Key::KEY_LEFTSHIFT.code(), 1),
                (Key::KEY_G.code(), 1),
                (Key::KEY_G.code(), 0),
                (Key::KEY_LEFTSHIFT.code(), 0),
                (Key::KEY_H.code(), 1),
                (Key::KEY_H.code(), 0),
            ]
        );
    }

    // --- K12c: эффективный CapsLock для инъекции ---------------------------

    #[test]
    fn effective_caps_lock_fact_takes_priority_over_tracked() {
        // LED-факт приоритетен в обе стороны: рассинхрон tracked-модели
        // (KEY_CAPSLOCK мимо ридера) не должен портить инъекцию.
        assert!(effective_caps_lock(false, Some(true)));
        assert!(!effective_caps_lock(true, Some(false)));
    }

    #[test]
    fn effective_caps_lock_falls_back_to_tracked_without_fact() {
        // Факт недоступен (нет /dev/input, ни одного читаемого устройства):
        // работает прежняя tracked-модель.
        assert!(effective_caps_lock(true, None));
        assert!(!effective_caps_lock(false, None));
    }

    #[test]
    fn caps_discovery_cache_discovers_once_and_rediscovers_after_last_drop() {
        // M14: чистое ядро кэша обнаружения — enumerate один раз, список
        // переиспользуется; выбывание последнего устройства возвращает
        // кэш в «нужно обнаружение». Дескрипторы — строки-заглушки.
        let mut cache: DiscoveredDevices<String> = DiscoveredDevices::new();
        assert!(cache.needs_discovery(), "пустой кэш обязан обнаруживать");

        let event3 = PathBuf::from("/dev/input/event3");
        let event4 = PathBuf::from("/dev/input/event4");
        cache.store(vec![
            (event3.clone(), "kbd-a".to_string()),
            (event4.clone(), "kbd-b".to_string()),
        ]);
        assert!(!cache.needs_discovery(), "заполненный кэш не обнаруживает повторно");
        assert_eq!(cache.entries_mut().len(), 2);

        // Снятие несуществующего пути — no-op.
        cache.drop_path(&PathBuf::from("/dev/input/event99"));
        assert_eq!(cache.entries_mut().len(), 2);

        cache.drop_path(&event3);
        assert!(!cache.needs_discovery(), "второе устройство ещё в кэше");

        cache.drop_path(&event4);
        assert!(
            cache.needs_discovery(),
            "последнее устройство выбыло — следующий запрос переобнаружит набор"
        );
    }

    #[test]
    fn led_query_keyboard_filter_matches_letter_keyboards_only() {
        // Эвристика буквенных клавиатур: A/Z/Space/Enter — как у демона
        // (interactive.rs is_keyboard_device). Проверяем чистую логику на
        // сообщениях без /dev/input: достаточно контракта «фильтр живёт на
        // supported_keys()», сам Device в unit-тесте не конструируется.
        // (Живая проверка LED-запроса — ignored-тест ниже.)
        assert!(is_led_query_keyboard_matches(&[
            Key::KEY_A,
            Key::KEY_Z,
            Key::KEY_SPACE,
            Key::KEY_ENTER
        ]));
        assert!(!is_led_query_keyboard_matches(&[
            Key::BTN_LEFT,
            Key::BTN_RIGHT
        ]));
        assert!(!is_led_query_keyboard_matches(&[
            Key::KEY_A,
            Key::KEY_SPACE
        ]));
    }

    /// Развёртка эвристики [`is_led_query_keyboard`] для теста без evdev
    /// Device: множество поддерживаемых клавиш задаётся срезом.
    fn is_led_query_keyboard_matches(keys: &[Key]) -> bool {
        let mut set = AttributeSet::<Key>::new();
        for key in keys {
            set.insert(*key);
        }
        set.contains(Key::KEY_A)
            && set.contains(Key::KEY_Z)
            && set.contains(Key::KEY_SPACE)
            && set.contains(Key::KEY_ENTER)
    }

    /// Живая интеграционная проверка (K12c): unit-среда не имеет /dev/input —
    /// запускать вручную на реальной машине: `cargo test -p myswitcher-platform
    /// -- --ignored query_physical_caps_lock`. Ожидаемо Some(_) на машине с
    /// физической клавиатурой и правами на /dev/input; None — среда без evdev.
    #[test]
    #[ignore = "live: читает /dev/input через EVIOCGLED; unit-среда не может открыть устройства"]
    fn query_physical_caps_lock_reads_live_led_state() {
        use crate::capabilities::has_readable_input_device;
        let fact = query_physical_caps_lock();
        if has_readable_input_device() {
            assert!(
                fact.is_some(),
                "на машине с читаемыми /dev/input устройствами LED-факт должен быть доступен"
            );
        } else {
            assert_eq!(
                fact, None,
                "без /dev/input факт недоступен (fallback tracked)"
            );
        }
    }
}
