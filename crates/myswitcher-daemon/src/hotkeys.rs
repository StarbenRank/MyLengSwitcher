use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use evdev::Key;
use myswitcher_config::{HotkeyConfig, HotkeyTimings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    ConvertLastWord,
    ConvertSelection,
    ToggleAuto,
    SwitchLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyBindings {
    pub convert_last_word: HotkeyBinding,
    pub convert_selection: HotkeyBinding,
    pub toggle_auto: HotkeyBinding,
    pub switch_layout: HotkeyBinding,
}

impl HotkeyBindings {
    /// X6: неподдерживаемая или пустая спецификация одного действия —
    /// не фатальная ошибка, а откат к дефолтному биндингу этого действия
    /// (`HotkeyConfig::default()`): битая строка в config.toml не должна
    /// держать демон в restart loop. Предупреждения возвращаются списком
    /// для лога и `last_error` вызывающего.
    pub fn from_config(config: &HotkeyConfig) -> (Self, Vec<String>) {
        let defaults = HotkeyConfig::default();
        let mut warnings = Vec::new();
        let mut parse_or_default = |action: &str, spec: &str, default_spec: &str| {
            match HotkeyBinding::parse(spec) {
                Ok(binding) => binding,
                Err(_) => {
                    warnings.push(format!(
                        "hotkey '{action}' = '{spec}' is not supported; using the default '{default_spec}'"
                    ));
                    HotkeyBinding::parse(default_spec)
                        .expect("default hotkey spec must always parse")
                }
            }
        };
        let bindings = Self {
            convert_last_word: parse_or_default(
                "convert_last_word",
                &config.convert_last_word,
                &defaults.convert_last_word,
            ),
            convert_selection: parse_or_default(
                "convert_selection",
                &config.convert_selection,
                &defaults.convert_selection,
            ),
            toggle_auto: parse_or_default(
                "toggle_auto",
                &config.toggle_auto,
                &defaults.toggle_auto,
            ),
            switch_layout: parse_or_default(
                "switch_layout",
                &config.switch_layout,
                &defaults.switch_layout,
            ),
        };
        (bindings, warnings)
    }

    pub fn action_for_press(
        &self,
        key: Key,
        modifiers: HotkeyModifiers,
    ) -> Option<(HotkeyAction, Vec<Key>)> {
        // ConvertLastWord раньше ConvertSelection: жест двойного Shift
        // означает «исправь слово, которое я только что набрал» (как
        // splitshift Caramba). Если оба действия назначены на одну клавишу,
        // selection-приоритет молча съедал жест (пустое выделение → Nothing,
        // пользователь видит «даблшифт не работает», сеанс 2026-11-06).
        [
            (HotkeyAction::ConvertLastWord, &self.convert_last_word),
            (HotkeyAction::ConvertSelection, &self.convert_selection),
            (HotkeyAction::ToggleAuto, &self.toggle_auto),
            (HotkeyAction::SwitchLayout, &self.switch_layout),
        ]
        .into_iter()
        .find_map(|(action, binding)| {
            binding
                .matches_press(key, modifiers)
                .then(|| (action, binding.consume_release_keys(key, modifiers)))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyBinding {
    DoubleShift,
    KeyCombo(KeyCombo),
    ModifierChord(ModifierChord),
}

/// A11: таблица поддерживаемых спецификаций хоткеев: нормализованная строка
/// (`trim` + ASCII-lowercase) → биндинг. Набор ключей и текст ошибки прежние;
/// новый ключ добавляется строкой таблицы, а не веткой `match`.
const SUPPORTED_HOTKEY_BINDINGS: &[(&str, HotkeyBinding)] = &[
    ("doubleshift", HotkeyBinding::DoubleShift),
    (
        "pause",
        HotkeyBinding::KeyCombo(KeyCombo::new(Key::KEY_PAUSE)),
    ),
    (
        "ctrl+pause",
        HotkeyBinding::KeyCombo(KeyCombo::with_modifiers(
            Key::KEY_PAUSE,
            HotkeyModifiers {
                ctrl: true,
                shift: false,
                alt: false,
                meta: false,
            },
        )),
    ),
    (
        "alt+pause",
        HotkeyBinding::KeyCombo(KeyCombo::with_modifiers(
            Key::KEY_PAUSE,
            HotkeyModifiers {
                ctrl: false,
                shift: false,
                alt: true,
                meta: false,
            },
        )),
    ),
    (
        "shift+pause",
        HotkeyBinding::KeyCombo(KeyCombo::with_modifiers(
            Key::KEY_PAUSE,
            HotkeyModifiers {
                ctrl: false,
                shift: true,
                alt: false,
                meta: false,
            },
        )),
    ),
    (
        "ctrl+shift+space",
        HotkeyBinding::KeyCombo(KeyCombo::with_modifiers(
            Key::KEY_SPACE,
            HotkeyModifiers {
                ctrl: true,
                shift: true,
                alt: false,
                meta: false,
            },
        )),
    ),
    (
        "ctrl+space",
        HotkeyBinding::KeyCombo(KeyCombo::with_modifiers(
            Key::KEY_SPACE,
            HotkeyModifiers {
                ctrl: true,
                shift: false,
                alt: false,
                meta: false,
            },
        )),
    ),
    (
        "shift",
        HotkeyBinding::ModifierChord(ModifierChord::single(ModifierKey::Shift)),
    ),
    (
        "caps lock",
        HotkeyBinding::KeyCombo(KeyCombo::new(Key::KEY_CAPSLOCK)),
    ),
    (
        "alt+shift",
        HotkeyBinding::ModifierChord(ModifierChord::pair(ModifierKey::Alt, ModifierKey::Shift)),
    ),
    (
        "ctrl+shift",
        HotkeyBinding::ModifierChord(ModifierChord::pair(ModifierKey::Ctrl, ModifierKey::Shift)),
    ),
];

impl HotkeyBinding {
    pub fn parse(spec: &str) -> Result<Self> {
        let normalized = spec.trim().to_ascii_lowercase();
        let Some((_, binding)) = SUPPORTED_HOTKEY_BINDINGS
            .iter()
            .find(|(key, _)| *key == normalized)
        else {
            bail!("unsupported hotkey binding: {spec}");
        };
        Ok(binding.clone())
    }

    pub fn is_double_shift(&self) -> bool {
        matches!(self, Self::DoubleShift)
    }

    pub fn matches_press(&self, key: Key, modifiers: HotkeyModifiers) -> bool {
        match self {
            Self::DoubleShift => false,
            Self::KeyCombo(combo) => combo.matches_press(key, modifiers),
            Self::ModifierChord(chord) => chord.matches_press(key, modifiers),
        }
    }

    pub fn consume_release_keys(&self, key: Key, modifiers: HotkeyModifiers) -> Vec<Key> {
        match self {
            Self::DoubleShift => vec![key],
            Self::KeyCombo(_) => vec![key],
            Self::ModifierChord(chord) => chord.consume_release_keys(key, modifiers),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

impl HotkeyModifiers {
    fn exact_match(self, required: HotkeyModifiers) -> bool {
        self.ctrl == required.ctrl
            && self.shift == required.shift
            && self.alt == required.alt
            && self.meta == required.meta
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    key: Key,
    modifiers: HotkeyModifiers,
}

impl KeyCombo {
    const fn new(key: Key) -> Self {
        Self {
            key,
            modifiers: HotkeyModifiers {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false,
            },
        }
    }

    const fn with_modifiers(key: Key, modifiers: HotkeyModifiers) -> Self {
        Self { key, modifiers }
    }

    fn matches_press(&self, key: Key, modifiers: HotkeyModifiers) -> bool {
        key == self.key && modifiers.exact_match(self.modifiers)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifierChord {
    first: ModifierKey,
    second: Option<ModifierKey>,
}

impl ModifierChord {
    const fn single(first: ModifierKey) -> Self {
        Self {
            first,
            second: None,
        }
    }

    const fn pair(first: ModifierKey, second: ModifierKey) -> Self {
        Self {
            first,
            second: Some(second),
        }
    }

    fn matches_press(&self, key: Key, modifiers: HotkeyModifiers) -> bool {
        match self.second {
            None => self.first.matches_key(key) && modifiers.exact_match(self.first.mask()),
            Some(second) => {
                let expected = self.first.mask().merge(second.mask());
                (self.first.matches_key(key) || second.matches_key(key))
                    && modifiers.exact_match(expected)
            }
        }
    }

    fn consume_release_keys(&self, key: Key, _modifiers: HotkeyModifiers) -> Vec<Key> {
        // M9: аккорд потребляет только нажатие сработавшей клавиши. Остальные
        // модификаторы аккорда нажаты раньше и уже переадресованы системе —
        // глотать их отпускания (и тем более вторую сторону) нельзя, иначе
        // модификатор залипает. Симметрия: key был поглощён нажатием, значит
        // поглощается только его отпускание.
        vec![key]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModifierKey {
    Shift,
    Ctrl,
    Alt,
}

impl ModifierKey {
    fn matches_key(self, key: Key) -> bool {
        match self {
            Self::Shift => matches!(key, Key::KEY_LEFTSHIFT | Key::KEY_RIGHTSHIFT),
            Self::Ctrl => matches!(key, Key::KEY_LEFTCTRL | Key::KEY_RIGHTCTRL),
            Self::Alt => matches!(key, Key::KEY_LEFTALT | Key::KEY_RIGHTALT),
        }
    }

    fn mask(self) -> HotkeyModifiers {
        match self {
            Self::Shift => HotkeyModifiers {
                shift: true,
                ..HotkeyModifiers::default()
            },
            Self::Ctrl => HotkeyModifiers {
                ctrl: true,
                ..HotkeyModifiers::default()
            },
            Self::Alt => HotkeyModifiers {
                alt: true,
                ..HotkeyModifiers::default()
            },
        }
    }


}

trait MergeModifiers {
    fn merge(self, rhs: HotkeyModifiers) -> HotkeyModifiers;
}

impl MergeModifiers for HotkeyModifiers {
    fn merge(self, rhs: HotkeyModifiers) -> HotkeyModifiers {
        HotkeyModifiers {
            ctrl: self.ctrl || rhs.ctrl,
            shift: self.shift || rhs.shift,
            alt: self.alt || rhs.alt,
            meta: self.meta || rhs.meta,
        }
    }
}

// ---------------------------------------------------------------------------
// Стейт-машина двойного Shift (T1.5, паритет Caramba: тайминги 100/300/750)
// ---------------------------------------------------------------------------

/// Тайминги стейт-машины DoubleShift (T1.5), приведённые к `Duration`.
/// Источник значений — секция `[hotkeys.timings]` конфига.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitShiftTimings {
    /// Окно для нажатия второго тапа после отпускания первого: пауза больше
    /// окна начинает новую последовательность.
    pub window: Duration,
    /// Минимальная пауза между тапами: защита от дребезга контактов и
    /// слишком быстрого набора.
    pub min_gap: Duration,
    /// Удержание Shift дольше этого срока — не тап, а модификатор: жест
    /// отменяется.
    pub hold_cancel: Duration,
}

impl SplitShiftTimings {
    pub fn from_config(timings: &HotkeyTimings) -> Self {
        Self {
            window: Duration::from_millis(timings.splitshift_window_ms),
            min_gap: Duration::from_millis(timings.splitshift_min_gap_ms),
            hold_cancel: Duration::from_millis(timings.splitshift_hold_cancel_ms),
        }
    }
}

/// Какая клавиша Shift нажата: тап завершается только когда отпущены ВСЕ
/// удерживаемые клавиши Shift (иначе отпускание одной из двух уже зажатых
/// ложно завершало тап).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftSide {
    Left,
    Right,
}

impl ShiftSide {
    pub fn from_key(key: Key) -> Option<Self> {
        match key {
            Key::KEY_LEFTSHIFT => Some(Self::Left),
            Key::KEY_RIGHTSHIFT => Some(Self::Right),
            _ => None,
        }
    }
}

/// Удерживаемые в данный момент клавиши Shift (повторные нажатия той же
/// клавиши идемпотентны).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HeldShifts {
    left: bool,
    right: bool,
}

impl HeldShifts {
    fn press(&mut self, side: ShiftSide) {
        match side {
            ShiftSide::Left => self.left = true,
            ShiftSide::Right => self.right = true,
        }
    }

    /// Снимает клавишу; `true` — теперь не удерживается ни одной клавиши Shift.
    fn release(&mut self, side: ShiftSide) -> bool {
        match side {
            ShiftSide::Left => self.left = false,
            ShiftSide::Right => self.right = false,
        }
        !self.left && !self.right
    }

    fn clear(&mut self) {
        self.left = false;
        self.right = false;
    }
}

/// Фаза стейт-машины двойного Shift (аналог автомата 0..5 в Caramba).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoubleShiftPhase {
    /// Жест не идёт.
    Idle,
    /// Первый тап нажат и ещё не отпущен.
    FirstTapHeld { pressed_at: Instant },
    /// Первый тап завершён, ожидается второй в пределах окна.
    AwaitSecondTap { first_released_at: Instant },
}

/// Стейт-машина двойного Shift (T1.5): жест — два тапа Shift, у которого
/// пауза между отпусканием первого тапа и нажатием второго лежит в диапазоне
/// `[min_gap, window]`, между тапами нет других клавиш, а ни одно удержание
/// Shift не длится дольше `hold_cancel` (иначе это модификатор, а не тап).
///
/// Жест срабатывает на нажатии второго тапа (как и прежняя реализация):
/// конвертация запускается, не дожидаясь его отпускания.
///
/// Время передаётся снаружи (`now: Instant`), поэтому граничные тесты
/// детерминированы и не зависят от реальных задержек планировщика.
#[derive(Debug)]
pub struct DoubleShiftDetector {
    phase: DoubleShiftPhase,
    held: HeldShifts,
}

impl Default for DoubleShiftDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl DoubleShiftDetector {
    pub fn new() -> Self {
        Self {
            phase: DoubleShiftPhase::Idle,
            held: HeldShifts::default(),
        }
    }

    /// Нажатие Shift. Возвращает `true`, когда жест распознан: нажатие
    /// второго тапа в окне после завершённого первого.
    pub fn on_shift_press(
        &mut self,
        side: ShiftSide,
        now: Instant,
        timings: &SplitShiftTimings,
    ) -> bool {
        self.held.press(side);
        match self.phase {
            DoubleShiftPhase::Idle => {
                self.phase = DoubleShiftPhase::FirstTapHeld { pressed_at: now };
            }
            // Вторая клавиша Shift нажата, пока первая ещё удерживается:
            // тап продолжается, отсчёт остаётся у первого нажатия.
            DoubleShiftPhase::FirstTapHeld { .. } => {}
            DoubleShiftPhase::AwaitSecondTap { first_released_at } => {
                let gap = now.saturating_duration_since(first_released_at);
                self.phase = DoubleShiftPhase::FirstTapHeld { pressed_at: now };
                if gap < timings.min_gap {
                    // Слишком быстро: дребезг или часть быстрого набора —
                    // это нажатие открывает новую последовательность.
                } else if gap <= timings.window {
                    // Второй тап в окне: жест распознан.
                    self.phase = DoubleShiftPhase::Idle;
                    return true;
                }
                // Пауза больше окна: нажатие начинает новую последовательность.
            }
        }
        false
    }

    /// Отпускание Shift: завершает тап, если Shift удерживался недолго;
    /// длинное удержание отменяет жест. Тап завершается только когда
    /// отпущены все удерживаемые клавиши Shift.
    pub fn on_shift_release(
        &mut self,
        side: ShiftSide,
        now: Instant,
        timings: &SplitShiftTimings,
    ) {
        if !self.held.release(side) {
            return;
        }
        if let DoubleShiftPhase::FirstTapHeld { pressed_at } = self.phase {
            self.phase = if now.saturating_duration_since(pressed_at) >= timings.hold_cancel {
                // Удержание — это модификатор (заглавные, выделение), не тап.
                DoubleShiftPhase::Idle
            } else {
                DoubleShiftPhase::AwaitSecondTap {
                    first_released_at: now,
                }
            };
        }
        // Отпускания вне первого тапа (второй тап после сработавшего жеста,
        // повторные отпускания) на распознавание не влияют.
    }

    /// Другая клавиша (или клик мыши, или сработавший хоткей) между тапами
    /// отменяет жест.
    pub fn on_other_key_press(&mut self) {
        self.phase = DoubleShiftPhase::Idle;
        self.held.clear();
    }
}

// ---------------------------------------------------------------------------
// Стейт-машина одиночного Shift
// ---------------------------------------------------------------------------

/// Фаза стейт-машины одиночного Shift (T3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SingleShiftPhase {
    /// Жест не идёт.
    Idle,
    /// Shift нажат и ещё не отпущен.
    TapHeld { pressed_at: Instant },
    /// Тап завершён, ждём истечения окна: если за окно не пришёл ни второй
    /// тап, ни другая клавиша — жест распознан.
    AwaitExpiry { released_at: Instant },
}

/// Стейт-машина одиночного Shift: одиночный тап
/// Shift (нажатие+отпускание, между которыми и в течение
/// `features.singleshift_window_ms` после отпускания нет других клавиш)
/// переключает раскладку последнего слова на противоположную.
///
/// Допущение: семантика одиночного тапа в Caramba не
/// восстановлена; здесь принято, что это конвертация последнего слова
/// механикой replace_last_token (interactive.rs) с target =
/// opposite(active_layout). Поведение выключается флагом
/// `features.singleshift` (default off).
///
/// Конфликт с двойным Shift (T1.5) разрешён в пользу двойного: жест
/// срабатывает только при истечении окна без второго тапа — нажатие второго
/// тапа в окне сбрасывает одиночный жест ([`Self::on_shift_press`]), и
/// двойной детект, который видит оба тапа и срабатывает на нажатии второго,
/// успевает раньше. Отпускание тапа «заводит» жест ([`Self::on_shift_release`]),
/// а распознавание выполняет вызывающий код опросом [`Self::take_expired`]
/// (по тику цикла бэкенда и перед обработкой очередного события) — время
/// передаётся снаружи, поэтому тесты детерминированы.
#[derive(Debug)]
pub struct SingleShiftDetector {
    phase: SingleShiftPhase,
    held: HeldShifts,
}

impl Default for SingleShiftDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl SingleShiftDetector {
    pub fn new() -> Self {
        Self {
            phase: SingleShiftPhase::Idle,
            held: HeldShifts::default(),
        }
    }

    /// Жест ждёт истечения окна (тап завершён, решение ещё не принято).
    pub fn is_awaiting_expiry(&self) -> bool {
        matches!(self.phase, SingleShiftPhase::AwaitExpiry { .. })
    }

    /// Нажатие Shift. Второй тап в окне (и вообще любое нажатие Shift, пока
    /// жест ждёт истечения) отменяет одиночный жест в пользу двойного;
    /// нажатие открывает новый тап. Как и в DoubleShift, обе клавиши Shift
    /// продолжают один тап.
    pub fn on_shift_press(&mut self, side: ShiftSide, now: Instant) {
        self.held.press(side);
        self.phase = match self.phase {
            SingleShiftPhase::Idle | SingleShiftPhase::AwaitExpiry { .. } => {
                SingleShiftPhase::TapHeld { pressed_at: now }
            }
            SingleShiftPhase::TapHeld { .. } => self.phase,
        };
    }

    /// Отпускание Shift: завершает тап и заводит ожидание истечения окна,
    /// если удержание не превысило `hold_cancel` (длинное удержание — это
    /// модификатор, а не тап, жест отменяется).
    pub fn on_shift_release(&mut self, side: ShiftSide, now: Instant, hold_cancel: Duration) {
        if !self.held.release(side) {
            return;
        }
        if let SingleShiftPhase::TapHeld { pressed_at } = self.phase {
            self.phase = if now.saturating_duration_since(pressed_at) >= hold_cancel {
                SingleShiftPhase::Idle
            } else {
                SingleShiftPhase::AwaitExpiry { released_at: now }
            };
        }
        // Отпускания вне тапа (второй тап после сработавшего жеста, повторные
        // отпускания) на распознавание не влияют.
    }

    /// Другая клавиша (или клик мыши, или сработавший хоткей) отменяет жест:
    /// токен или позиция курсора изменились — конвертировать «последнее
    /// слово» больше нельзя.
    pub fn on_other_key_press(&mut self) {
        self.phase = SingleShiftPhase::Idle;
        self.held.clear();
    }

    /// Опрос истечения окна: `true` — жест распознан (тап был завершён,
    /// окно истекло) и потреблён; следующий вызов начнёт с `Idle`.
    /// Срабатывает и ровно на границе (`now == released_at + window`).
    pub fn take_expired(&mut self, now: Instant, window: Duration) -> bool {
        match self.phase {
            SingleShiftPhase::AwaitExpiry { released_at }
                if now.saturating_duration_since(released_at) >= window =>
            {
                self.phase = SingleShiftPhase::Idle;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn parses_default_hotkeys() {
        let (bindings, warnings) = HotkeyBindings::from_config(&HotkeyConfig::default());
        assert!(warnings.is_empty(), "default config must not warn: {warnings:?}");
        assert!(bindings.convert_last_word.is_double_shift());
        assert!(matches!(
            bindings.convert_selection,
            HotkeyBinding::KeyCombo(_)
        ));
        assert!(matches!(bindings.toggle_auto, HotkeyBinding::KeyCombo(_)));
        assert!(matches!(
            bindings.switch_layout,
            HotkeyBinding::ModifierChord(_)
        ));
    }

    // X6: неподдерживаемая спецификация западает в дефолт своего
    // действия с ровно одним предупреждением, а не валит парсинг целиком.
    #[test]
    fn unsupported_hotkey_spec_falls_back_to_default_with_one_warning() {
        let config = HotkeyConfig {
            convert_last_word: "foo+bar".to_string(),
            ..Default::default()
        };

        let (bindings, warnings) = HotkeyBindings::from_config(&config);
        let (defaults, _) = HotkeyBindings::from_config(&HotkeyConfig::default());
        assert_eq!(bindings.convert_last_word, defaults.convert_last_word);
        assert!(bindings.convert_last_word.is_double_shift());
        assert_eq!(bindings.convert_selection, defaults.convert_selection);
        assert_eq!(bindings.toggle_auto, defaults.toggle_auto);
        assert_eq!(bindings.switch_layout, defaults.switch_layout);
        assert_eq!(warnings.len(), 1, "exactly one warning expected: {warnings:?}");
        assert!(
            warnings[0].contains("convert_last_word") && warnings[0].contains("foo+bar"),
            "warning must name the action and the bad spec: {}", warnings[0]
        );
    }

    #[test]
    fn empty_hotkey_spec_falls_back_to_default_with_warning() {
        let config = HotkeyConfig {
            toggle_auto: String::new(),
            ..Default::default()
        };

        let (bindings, warnings) = HotkeyBindings::from_config(&config);
        let (defaults, _) = HotkeyBindings::from_config(&HotkeyConfig::default());
        assert_eq!(bindings.toggle_auto, defaults.toggle_auto);
        assert_eq!(warnings.len(), 1, "exactly one warning expected: {warnings:?}");
    }

    #[test]
    fn valid_custom_hotkey_spec_is_kept_without_warnings() {
        let config = HotkeyConfig {
            toggle_auto: "Ctrl+Space".to_string(),
            ..Default::default()
        };

        let (bindings, warnings) = HotkeyBindings::from_config(&config);
        assert!(warnings.is_empty(), "valid custom spec must not warn: {warnings:?}");
        assert_eq!(
            bindings.toggle_auto,
            HotkeyBinding::parse("Ctrl+Space").expect("supported spec must parse")
        );
    }

    #[test]
    fn matches_space_combo_with_exact_modifiers() {
        let binding = HotkeyBinding::parse("Ctrl+Shift+Space").unwrap();
        assert!(binding.matches_press(
            Key::KEY_SPACE,
            HotkeyModifiers {
                ctrl: true,
                shift: true,
                ..HotkeyModifiers::default()
            }
        ));
        assert!(!binding.matches_press(
            Key::KEY_SPACE,
            HotkeyModifiers {
                ctrl: true,
                ..HotkeyModifiers::default()
            }
        ));
    }

    #[test]
    fn matches_modifier_chord_in_any_order() {
        let binding = HotkeyBinding::parse("Alt+Shift").unwrap();
        assert!(binding.matches_press(
            Key::KEY_LEFTSHIFT,
            HotkeyModifiers {
                alt: true,
                shift: true,
                ..HotkeyModifiers::default()
            }
        ));
        assert!(binding.matches_press(
            Key::KEY_LEFTALT,
            HotkeyModifiers {
                alt: true,
                shift: true,
                ..HotkeyModifiers::default()
            }
        ));
    }

    #[test]
    fn modifier_chord_consumes_only_triggering_key_release() {
        // M9: Alt+Shift потребляет только нажатие сработавшей клавиши;
        // отпускания ранее переадресованных модификаторов и «вторая сторона»
        // в список подавляемых отпусканий не попадают.
        let binding = HotkeyBinding::parse("Alt+Shift").unwrap();
        let modifiers = HotkeyModifiers {
            alt: true,
            shift: true,
            ..HotkeyModifiers::default()
        };
        assert_eq!(
            binding.consume_release_keys(Key::KEY_LEFTSHIFT, modifiers),
            vec![Key::KEY_LEFTSHIFT]
        );
        assert_eq!(
            binding.consume_release_keys(Key::KEY_LEFTALT, modifiers),
            vec![Key::KEY_LEFTALT]
        );
    }

    #[test]
    fn rejects_unknown_hotkey() {
        assert!(HotkeyBinding::parse("Ctrl+Alt+Delete").is_err());
    }

    // --- Стейт-машина DoubleShift (T1.5): границы таймингов 30/300/750 ---

    fn default_timings() -> SplitShiftTimings {
        SplitShiftTimings::from_config(&HotkeyTimings::default())
    }

    /// Момент `ms` миллисекунд после начала сценария: тесты передают время
    /// явно, поэтому не зависят от реальных задержек.
    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// Полный тап: нажатие и отпускание Shift.
    fn tap(
        detector: &mut DoubleShiftDetector,
        base: Instant,
        press_ms: u64,
        release_ms: u64,
        timings: &SplitShiftTimings,
    ) {
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, press_ms), timings));
        detector.on_shift_release(ShiftSide::Left, at(base, release_ms), timings);
    }

    #[test]
    fn splitshift_timings_from_config_maps_values() {
        let timings = SplitShiftTimings::from_config(&HotkeyTimings {
            splitshift_window_ms: 11,
            splitshift_min_gap_ms: 22,
            splitshift_hold_cancel_ms: 33,
        });
        assert_eq!(timings.window, Duration::from_millis(11));
        assert_eq!(timings.min_gap, Duration::from_millis(22));
        assert_eq!(timings.hold_cancel, Duration::from_millis(33));
    }

    #[test]
    fn double_shift_triggers_at_min_gap_boundary() {
        // Пауза между тапами ровно 30 мс (min_gap по умолчанию) —
        // жест срабатывает.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        assert!(
            detector.on_shift_press(ShiftSide::Left, at(base, 80), &timings),
            "gap of exactly min_gap (30 ms) must trigger"
        );
    }

    #[test]
    fn double_shift_triggers_at_window_boundary() {
        // Пауза между тапами ровно 300 мс (window) —
        // жест срабатывает.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        assert!(
            detector.on_shift_press(ShiftSide::Left, at(base, 350), &timings),
            "gap of exactly window (300 ms) must trigger"
        );
    }

    #[test]
    fn double_shift_gap_below_min_gap_is_rejected() {
        // Пауза 29 мс — дребезг или слишком быстрый набор: жест не
        // срабатывает, нажатие начинает новую последовательность.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 79), &timings));
    }

    #[test]
    fn double_shift_gap_above_window_is_rejected() {
        // Пауза 301 мс — окно истекло: жест не срабатывает.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 351), &timings));
    }

    #[test]
    fn double_shift_hold_at_cancel_limit_is_not_a_tap() {
        // удержание 750 мс — отмена. Дискриминатор:
        // следующий одиночный тап НЕ срабатывает как второй — при отсутствии
        // отмены удержания пауза 100 мс после него дала бы жест.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 750, &timings);
        assert!(
            !detector.on_shift_press(ShiftSide::Left, at(base, 850), &timings),
            "a 750 ms hold must cancel the gesture, not arm a first tap"
        );
    }

    #[test]
    fn double_shift_hold_just_under_limit_is_a_tap() {
        // Удержание 749 мс — ещё тап: тот же интервал 100 мс до второго тапа,
        // что и в тесте отмены, но здесь жест срабатывает.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 749, &timings);
        assert!(detector.on_shift_press(ShiftSide::Left, at(base, 849), &timings));
    }

    #[test]
    fn double_shift_other_key_between_taps_cancels() {
        // чужая клавиша между тапами отменяет жест.
        // Без отмены пауза 100 мс после первого тапа сработала бы.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        detector.on_other_key_press();
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 150), &timings));
    }

    #[test]
    fn double_shift_other_key_during_first_tap_cancels() {
        // Буква, набранная с зажатым Shift (заглавная), тоже отменяет жест.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 0), &timings));
        detector.on_other_key_press();
        detector.on_shift_release(ShiftSide::Left, at(base, 50), &timings);
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 150), &timings));
    }

    #[test]
    fn double_shift_contact_bounce_does_not_trigger() {
        // Дребезг контактов: пачка быстрых нажатий-отпусканий (пауза 10 мс
        // между тапами) не срабатывает ни на одном нажатии.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        for (press_ms, release_ms) in [(0, 20), (30, 50), (60, 80), (90, 110)] {
            assert!(
                !detector.on_shift_press(ShiftSide::Left, at(base, press_ms), &timings),
                "bounce at {press_ms} ms must not trigger"
            );
            detector.on_shift_release(ShiftSide::Left, at(base, release_ms), &timings);
        }
    }

    #[test]
    fn double_shift_second_shift_while_first_held_keeps_first_tap() {
        // Обе клавиши Shift нажаты: тап продолжает отсчитываться от первого
        // нажатия, а не перезапускается.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 0), &timings));
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 10), &timings));
        detector.on_shift_release(ShiftSide::Left, at(base, 60), &timings);
        assert!(detector.on_shift_press(ShiftSide::Left, at(base, 160), &timings));
    }

    #[test]
    fn double_shift_tap_ends_only_when_all_held_shifts_released() {
        // Left pressed, then Right pressed: releasing Left must NOT end the
        // tap (Right still held); releasing Right ends it, so the next press
        // inside the window is recognised as the second tap.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 0), &timings));
        assert!(!detector.on_shift_press(ShiftSide::Right, at(base, 10), &timings));
        detector.on_shift_release(ShiftSide::Left, at(base, 60), &timings);
        // Left release must NOT end the tap while Right is still held.
        assert!(
            matches!(detector.phase, DoubleShiftPhase::FirstTapHeld { .. }),
            "left release must not end the tap while right shift is held"
        );
        detector.on_shift_release(ShiftSide::Right, at(base, 70), &timings);
        assert!(
            matches!(detector.phase, DoubleShiftPhase::AwaitSecondTap { .. }),
            "right release (all shifts released) must end the tap"
        );
        assert!(detector.on_shift_press(ShiftSide::Left, at(base, 170), &timings));
    }

    #[test]
    fn double_shift_window_expired_press_restarts_sequence() {
        // После истечения окна нажатие открывает новую последовательность:
        // следующий тап срабатывает уже относительно него.
        let timings = default_timings();
        let base = Instant::now();
        let mut detector = DoubleShiftDetector::new();

        tap(&mut detector, base, 0, 50, &timings);
        assert!(!detector.on_shift_press(ShiftSide::Left, at(base, 400), &timings));
        detector.on_shift_release(ShiftSide::Left, at(base, 450), &timings);
        assert!(detector.on_shift_press(ShiftSide::Left, at(base, 600), &timings));
    }

    #[test]
    fn double_shift_timings_come_from_config() {
        // все тайминги берутся из конфига. Одна и та
        // же последовательность (удержание 300 мс, пауза 500 мс) не
        // срабатывает с дефолтными таймингами (окно 300, hold_cancel 750),
        // но срабатывает с таймингами из конфига (окно 1000, hold_cancel
        // 2000, min_gap 5).
        let base = Instant::now();

        let mut detector = DoubleShiftDetector::new();
        tap(&mut detector, base, 0, 300, &default_timings());
        assert!(
            !detector.on_shift_press(ShiftSide::Left, at(base, 800), &default_timings()),
            "500 ms gap must not trigger with default window (300 ms)"
        );

        let custom = SplitShiftTimings::from_config(&HotkeyTimings {
            splitshift_window_ms: 1000,
            splitshift_min_gap_ms: 5,
            splitshift_hold_cancel_ms: 2000,
        });
        let mut detector = DoubleShiftDetector::new();
        tap(&mut detector, base, 0, 300, &custom);
        assert!(
            detector.on_shift_press(ShiftSide::Left, at(base, 800), &custom),
            "500 ms gap must trigger with window = 1000 ms from config"
        );
    }

    // --- Стейт-машина SingleShift (T3.3, Д4) -------------------------------

    const WINDOW: Duration = Duration::from_millis(350);
    const HOLD_CANCEL: Duration = Duration::from_millis(750);

    /// Полный тап для SingleShiftDetector: нажатие и отпускание Shift.
    fn single_tap(
        detector: &mut SingleShiftDetector,
        base: Instant,
        press_ms: u64,
        release_ms: u64,
    ) {
        detector.on_shift_press(ShiftSide::Left, at(base, press_ms));
        detector.on_shift_release(ShiftSide::Left, at(base, release_ms), HOLD_CANCEL);
    }

    #[test]
    fn single_shift_fires_at_window_expiry() {
        // одиночный тап срабатывает при включённом
        // жесте — на истечении окна (ровно 350 мс после отпускания на 50 мс,
        // то есть на 400 мс сценария), если второй тап не пришёл.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        single_tap(&mut detector, base, 0, 50);
        assert!(detector.is_awaiting_expiry());
        assert!(!detector.take_expired(at(base, 399), WINDOW));
        assert!(
            detector.take_expired(at(base, 400), WINDOW),
            "expiry at exactly the window boundary (350 ms after release) must fire"
        );
        // Жест потреблён: повторный опрос не срабатывает.
        assert!(!detector.take_expired(at(base, 450), WINDOW));
    }

    #[test]
    fn single_shift_second_tap_within_window_cancels() {
        // Конфликт с двойным Shift: второй тап пришёл в окно — одиночный
        // жест отменяется и не срабатывает даже после истечения окна.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        single_tap(&mut detector, base, 0, 50);
        detector.on_shift_press(ShiftSide::Left, at(base, 150));
        assert!(!detector.is_awaiting_expiry());
        assert!(!detector.take_expired(at(base, 500), WINDOW));
    }

    #[test]
    fn single_shift_hold_at_cancel_limit_is_not_a_tap() {
        // Удержание 750 мс (hold_cancel) — модификатор, а не тап: ожидание
        // окна не заводится, жест не срабатывает.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        detector.on_shift_press(ShiftSide::Left, at(base, 0));
        detector.on_shift_release(ShiftSide::Left, at(base, 750), HOLD_CANCEL);
        assert!(!detector.is_awaiting_expiry());
        assert!(!detector.take_expired(at(base, 1000), WINDOW));
    }

    #[test]
    fn single_shift_hold_just_under_limit_is_a_tap() {
        // Удержание 749 мс — ещё тап: окно заводится от отпускания.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        detector.on_shift_press(ShiftSide::Left, at(base, 0));
        detector.on_shift_release(ShiftSide::Left, at(base, 749), HOLD_CANCEL);
        assert!(detector.is_awaiting_expiry());
        assert!(detector.take_expired(at(base, 1099), WINDOW));
    }

    #[test]
    fn single_shift_other_key_cancels() {
        // Буква после завершённого тапа (следующее слово) отменяет жест.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        single_tap(&mut detector, base, 0, 50);
        detector.on_other_key_press();
        assert!(!detector.take_expired(at(base, 500), WINDOW));
    }

    #[test]
    fn single_shift_second_shift_key_while_held_keeps_first_tap() {
        // Обе клавиши Shift нажаты: тап продолжается от первого нажатия.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        detector.on_shift_press(ShiftSide::Left, at(base, 0));
        detector.on_shift_press(ShiftSide::Left, at(base, 10));
        detector.on_shift_release(ShiftSide::Left, at(base, 60), HOLD_CANCEL);
        assert!(detector.is_awaiting_expiry());
        assert!(detector.take_expired(at(base, 410), WINDOW));
    }

    #[test]
    fn single_shift_late_press_after_expiry_starts_new_tap() {
        // Нажатие Shift после истечения окна открывает новый тап: жест с
        // истёкшим окном должен быть потреблён до этого нажатия (опросом),
        // само нажатие уже не отменяет распознанный жест.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        single_tap(&mut detector, base, 0, 50);
        assert!(detector.take_expired(at(base, 400), WINDOW));
        detector.on_shift_press(ShiftSide::Left, at(base, 450));
        detector.on_shift_release(ShiftSide::Left, at(base, 500), HOLD_CANCEL);
        assert!(detector.is_awaiting_expiry());
        assert!(detector.take_expired(at(base, 850), WINDOW));
    }

    #[test]
    fn single_shift_repeat_taps_keep_sequence_alive() {
        // Быстрая пачка тапов (дребезг/быстрый набор): каждый следующий тап
        // в окне отменяет предыдущий одиночный жест, и без двойного
        // срабатывания ничего не конвертируется.
        let base = Instant::now();
        let mut detector = SingleShiftDetector::new();

        for (press_ms, release_ms) in [(0, 20), (30, 50), (60, 80)] {
            single_tap(&mut detector, base, press_ms, release_ms);
        }
        // Последний тап завершился на 80 мс: в окне опросов до 430 мс жест
        // ещё ждёт, срабатывает только на истечении.
        assert!(!detector.take_expired(at(base, 429), WINDOW));
        assert!(detector.take_expired(at(base, 430), WINDOW));
    }
}
