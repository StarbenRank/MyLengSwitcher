use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use evdev::{
    uinput::{VirtualDevice, VirtualDeviceBuilder},
    AttributeSet, Device, EventType, InputEvent, Key,
};
use myswitcher_core::Layout;
use x11rb::{
    connection::Connection, protocol::xproto, protocol::xtest::ConnectionExt as XTestExt,
    rust_connection::RustConnection,
};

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
    KeyPress { key: Key },
    KeyRelease { key: Key },
    // Repeat events are treated as Press for simplicity
    KeyRepeat { key: Key },
    /// Mouse button press. Serves only as a word boundary — the mouse is
    /// never captured, replayed or otherwise disturbed.
    MousePress { button: MouseButton },
    MouseRelease { button: MouseButton },
}

impl PlatformInputEvent {
    /// The key of a key event; `None` for mouse events.
    pub fn key(&self) -> Option<Key> {
        match *self {
            PlatformInputEvent::KeyPress { key }
            | PlatformInputEvent::KeyRelease { key }
            | PlatformInputEvent::KeyRepeat { key } => Some(key),
            PlatformInputEvent::MousePress { .. } | PlatformInputEvent::MouseRelease { .. } => None,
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
        self.emit_key_press(key)?;
        self.emit_key_release(key)
    }
    fn emit_char(&mut self, layout: Layout, ch: char, caps_lock: bool) -> Result<()> {
        let keystroke = char_to_keystroke(layout, ch, caps_lock)
            .ok_or_else(|| anyhow!("cannot emit unsupported character '{ch}'"))?;
        if keystroke.shift {
            self.emit_key_press(Key::KEY_LEFTSHIFT)?;
        }
        self.emit_key_click(keystroke.key)?;
        if keystroke.shift {
            self.emit_key_release(Key::KEY_LEFTSHIFT)?;
        }
        Ok(())
    }
    fn backend_name(&self) -> &'static str;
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

    fn backend_name(&self) -> &'static str {
        "uinput"
    }
}

/// Injector using X11 XTest extension.
pub struct X11TestInjector {
    conn: RustConnection,
    delay_ms: u64,
}

impl X11TestInjector {
    pub fn new() -> Result<Self> {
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
        Ok(Self { conn, delay_ms: 12 })
    }
}

impl Injector for X11TestInjector {
    fn emit_key_press(&mut self, key: Key) -> Result<()> {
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
// Keystroke helpers (copied from daemon/interactive.rs to avoid circular deps)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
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
    parse_test_input_flag(std::env::var("MYSWITCHER_ACCEPT_TEST_INPUT").ok().as_deref())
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
    is_own_device_by_marker(name, path, "myswitcher virtual keyboard", accept_test_input())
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
    alpha: bool,
}

impl KeyMapEntry {
    fn output(&self, layout: Layout, shift: bool, caps_lock: bool) -> char {
        let (normal, shifted) = match layout {
            Layout::EnUs => (self.us_normal, self.us_shifted),
            Layout::Ru => (self.ru_normal, self.ru_shifted),
            Layout::Other(_) => (self.us_normal, self.us_shifted),
        };
        if !self.alpha {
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
        if !self.alpha {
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
    KeyMapEntry { key: Key::KEY_1, us_normal: '1', us_shifted: '!', ru_normal: '1', ru_shifted: '!', alpha: false },
    KeyMapEntry { key: Key::KEY_2, us_normal: '2', us_shifted: '@', ru_normal: '2', ru_shifted: '"', alpha: false },
    KeyMapEntry { key: Key::KEY_3, us_normal: '3', us_shifted: '#', ru_normal: '3', ru_shifted: '№', alpha: false },
    KeyMapEntry { key: Key::KEY_4, us_normal: '4', us_shifted: '$', ru_normal: '4', ru_shifted: ';', alpha: false },
    KeyMapEntry { key: Key::KEY_5, us_normal: '5', us_shifted: '%', ru_normal: '5', ru_shifted: '%', alpha: false },
    KeyMapEntry { key: Key::KEY_6, us_normal: '6', us_shifted: '^', ru_normal: '6', ru_shifted: ':', alpha: false },
    KeyMapEntry { key: Key::KEY_7, us_normal: '7', us_shifted: '&', ru_normal: '7', ru_shifted: '?', alpha: false },
    KeyMapEntry { key: Key::KEY_8, us_normal: '8', us_shifted: '*', ru_normal: '8', ru_shifted: '*', alpha: false },
    KeyMapEntry { key: Key::KEY_9, us_normal: '9', us_shifted: '(', ru_normal: '9', ru_shifted: '(', alpha: false },
    KeyMapEntry { key: Key::KEY_0, us_normal: '0', us_shifted: ')', ru_normal: '0', ru_shifted: ')', alpha: false },
    KeyMapEntry { key: Key::KEY_MINUS, us_normal: '-', us_shifted: '_', ru_normal: '-', ru_shifted: '_', alpha: false },
    KeyMapEntry { key: Key::KEY_EQUAL, us_normal: '=', us_shifted: '+', ru_normal: '=', ru_shifted: '+', alpha: false },
    KeyMapEntry { key: Key::KEY_Q, us_normal: 'q', us_shifted: 'Q', ru_normal: 'й', ru_shifted: 'Й', alpha: true },
    KeyMapEntry { key: Key::KEY_W, us_normal: 'w', us_shifted: 'W', ru_normal: 'ц', ru_shifted: 'Ц', alpha: true },
    KeyMapEntry { key: Key::KEY_E, us_normal: 'e', us_shifted: 'E', ru_normal: 'у', ru_shifted: 'У', alpha: true },
    KeyMapEntry { key: Key::KEY_R, us_normal: 'r', us_shifted: 'R', ru_normal: 'к', ru_shifted: 'К', alpha: true },
    KeyMapEntry { key: Key::KEY_T, us_normal: 't', us_shifted: 'T', ru_normal: 'е', ru_shifted: 'Е', alpha: true },
    KeyMapEntry { key: Key::KEY_Y, us_normal: 'y', us_shifted: 'Y', ru_normal: 'н', ru_shifted: 'Н', alpha: true },
    KeyMapEntry { key: Key::KEY_U, us_normal: 'u', us_shifted: 'U', ru_normal: 'г', ru_shifted: 'Г', alpha: true },
    KeyMapEntry { key: Key::KEY_I, us_normal: 'i', us_shifted: 'I', ru_normal: 'ш', ru_shifted: 'Ш', alpha: true },
    KeyMapEntry { key: Key::KEY_O, us_normal: 'o', us_shifted: 'O', ru_normal: 'щ', ru_shifted: 'Щ', alpha: true },
    KeyMapEntry { key: Key::KEY_P, us_normal: 'p', us_shifted: 'P', ru_normal: 'з', ru_shifted: 'З', alpha: true },
    KeyMapEntry { key: Key::KEY_LEFTBRACE, us_normal: '[', us_shifted: '{', ru_normal: 'х', ru_shifted: 'Х', alpha: false },
    KeyMapEntry { key: Key::KEY_RIGHTBRACE, us_normal: ']', us_shifted: '}', ru_normal: 'ъ', ru_shifted: 'Ъ', alpha: false },
    KeyMapEntry { key: Key::KEY_A, us_normal: 'a', us_shifted: 'A', ru_normal: 'ф', ru_shifted: 'Ф', alpha: true },
    KeyMapEntry { key: Key::KEY_S, us_normal: 's', us_shifted: 'S', ru_normal: 'ы', ru_shifted: 'Ы', alpha: true },
    KeyMapEntry { key: Key::KEY_D, us_normal: 'd', us_shifted: 'D', ru_normal: 'в', ru_shifted: 'В', alpha: true },
    KeyMapEntry { key: Key::KEY_F, us_normal: 'f', us_shifted: 'F', ru_normal: 'а', ru_shifted: 'А', alpha: true },
    KeyMapEntry { key: Key::KEY_G, us_normal: 'g', us_shifted: 'G', ru_normal: 'п', ru_shifted: 'П', alpha: true },
    KeyMapEntry { key: Key::KEY_H, us_normal: 'h', us_shifted: 'H', ru_normal: 'р', ru_shifted: 'Р', alpha: true },
    KeyMapEntry { key: Key::KEY_J, us_normal: 'j', us_shifted: 'J', ru_normal: 'о', ru_shifted: 'О', alpha: true },
    KeyMapEntry { key: Key::KEY_K, us_normal: 'k', us_shifted: 'K', ru_normal: 'л', ru_shifted: 'Л', alpha: true },
    KeyMapEntry { key: Key::KEY_L, us_normal: 'l', us_shifted: 'L', ru_normal: 'д', ru_shifted: 'Д', alpha: true },
    KeyMapEntry { key: Key::KEY_SEMICOLON, us_normal: ';', us_shifted: ':', ru_normal: 'ж', ru_shifted: 'Ж', alpha: false },
    KeyMapEntry { key: Key::KEY_APOSTROPHE, us_normal: '\'', us_shifted: '"', ru_normal: 'э', ru_shifted: 'Э', alpha: false },
    KeyMapEntry { key: Key::KEY_BACKSLASH, us_normal: '\\', us_shifted: '|', ru_normal: '\\', ru_shifted: '/', alpha: false },
    KeyMapEntry { key: Key::KEY_Z, us_normal: 'z', us_shifted: 'Z', ru_normal: 'я', ru_shifted: 'Я', alpha: true },
    KeyMapEntry { key: Key::KEY_X, us_normal: 'x', us_shifted: 'X', ru_normal: 'ч', ru_shifted: 'Ч', alpha: true },
    KeyMapEntry { key: Key::KEY_C, us_normal: 'c', us_shifted: 'C', ru_normal: 'с', ru_shifted: 'С', alpha: true },
    KeyMapEntry { key: Key::KEY_V, us_normal: 'v', us_shifted: 'V', ru_normal: 'м', ru_shifted: 'М', alpha: true },
    KeyMapEntry { key: Key::KEY_B, us_normal: 'b', us_shifted: 'B', ru_normal: 'и', ru_shifted: 'И', alpha: true },
    KeyMapEntry { key: Key::KEY_N, us_normal: 'n', us_shifted: 'N', ru_normal: 'т', ru_shifted: 'Т', alpha: true },
    KeyMapEntry { key: Key::KEY_M, us_normal: 'm', us_shifted: 'M', ru_normal: 'ь', ru_shifted: 'Ь', alpha: true },
    KeyMapEntry { key: Key::KEY_COMMA, us_normal: ',', us_shifted: '<', ru_normal: 'б', ru_shifted: 'Б', alpha: false },
    KeyMapEntry { key: Key::KEY_DOT, us_normal: '.', us_shifted: '>', ru_normal: 'ю', ru_shifted: 'Ю', alpha: false },
    KeyMapEntry { key: Key::KEY_SLASH, us_normal: '/', us_shifted: '?', ru_normal: '.', ru_shifted: ',', alpha: false },
    KeyMapEntry { key: Key::KEY_SPACE, us_normal: ' ', us_shifted: ' ', ru_normal: ' ', ru_shifted: ' ', alpha: false },
    KeyMapEntry { key: Key::KEY_GRAVE, us_normal: '`', us_shifted: '~', ru_normal: 'ё', ru_shifted: 'Ё', alpha: false },
    KeyMapEntry { key: Key::KEY_TAB, us_normal: '\t', us_shifted: '\t', ru_normal: '\t', ru_shifted: '\t', alpha: false },
    KeyMapEntry { key: Key::KEY_ENTER, us_normal: '\n', us_shifted: '\n', ru_normal: '\n', ru_shifted: '\n', alpha: false },
];

#[cfg(test)]
mod tests {
    use super::*;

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
}
