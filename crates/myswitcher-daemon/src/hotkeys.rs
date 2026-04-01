use anyhow::{bail, Result};
use evdev::Key;
use myswitcher_config::HotkeyConfig;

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
    pub fn from_config(config: &HotkeyConfig) -> Result<Self> {
        Ok(Self {
            convert_last_word: HotkeyBinding::parse(&config.convert_last_word)?,
            convert_selection: HotkeyBinding::parse(&config.convert_selection)?,
            toggle_auto: HotkeyBinding::parse(&config.toggle_auto)?,
            switch_layout: HotkeyBinding::parse(&config.switch_layout)?,
        })
    }

    pub fn action_for_press(
        &self,
        key: Key,
        modifiers: HotkeyModifiers,
    ) -> Option<(HotkeyAction, Vec<Key>)> {
        [
            (HotkeyAction::ConvertSelection, &self.convert_selection),
            (HotkeyAction::ConvertLastWord, &self.convert_last_word),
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

impl HotkeyBinding {
    pub fn parse(spec: &str) -> Result<Self> {
        let normalized = spec.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "doubleshift" => Ok(Self::DoubleShift),
            "pause" => Ok(Self::KeyCombo(KeyCombo::new(Key::KEY_PAUSE))),
            "ctrl+pause" => Ok(Self::KeyCombo(KeyCombo::with_modifiers(
                Key::KEY_PAUSE,
                HotkeyModifiers {
                    ctrl: true,
                    ..HotkeyModifiers::default()
                },
            ))),
            "alt+pause" => Ok(Self::KeyCombo(KeyCombo::with_modifiers(
                Key::KEY_PAUSE,
                HotkeyModifiers {
                    alt: true,
                    ..HotkeyModifiers::default()
                },
            ))),
            "shift+pause" => Ok(Self::KeyCombo(KeyCombo::with_modifiers(
                Key::KEY_PAUSE,
                HotkeyModifiers {
                    shift: true,
                    ..HotkeyModifiers::default()
                },
            ))),
            "ctrl+shift+space" => Ok(Self::KeyCombo(KeyCombo::with_modifiers(
                Key::KEY_SPACE,
                HotkeyModifiers {
                    ctrl: true,
                    shift: true,
                    ..HotkeyModifiers::default()
                },
            ))),
            "ctrl+space" => Ok(Self::KeyCombo(KeyCombo::with_modifiers(
                Key::KEY_SPACE,
                HotkeyModifiers {
                    ctrl: true,
                    ..HotkeyModifiers::default()
                },
            ))),
            "shift" => Ok(Self::ModifierChord(ModifierChord::single(
                ModifierKey::Shift,
            ))),
            "caps lock" => Ok(Self::KeyCombo(KeyCombo::new(Key::KEY_CAPSLOCK))),
            "alt+shift" => Ok(Self::ModifierChord(ModifierChord::pair(
                ModifierKey::Alt,
                ModifierKey::Shift,
            ))),
            "ctrl+shift" => Ok(Self::ModifierChord(ModifierChord::pair(
                ModifierKey::Ctrl,
                ModifierKey::Shift,
            ))),
            _ => bail!("unsupported hotkey binding: {spec}"),
        }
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
    fn new(key: Key) -> Self {
        Self {
            key,
            modifiers: HotkeyModifiers::default(),
        }
    }

    fn with_modifiers(key: Key, modifiers: HotkeyModifiers) -> Self {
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
    fn single(first: ModifierKey) -> Self {
        Self {
            first,
            second: None,
        }
    }

    fn pair(first: ModifierKey, second: ModifierKey) -> Self {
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

    fn consume_release_keys(&self, key: Key, modifiers: HotkeyModifiers) -> Vec<Key> {
        let mut keys = vec![key];
        if let Some(second) = self.second {
            if self.first.matches_key(key) {
                keys.extend(second.release_keys_if_pressed(modifiers));
            } else if second.matches_key(key) {
                keys.extend(self.first.release_keys_if_pressed(modifiers));
            }
        }
        keys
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

    fn release_keys_if_pressed(self, modifiers: HotkeyModifiers) -> Vec<Key> {
        match self {
            Self::Shift if modifiers.shift => vec![Key::KEY_LEFTSHIFT, Key::KEY_RIGHTSHIFT],
            Self::Ctrl if modifiers.ctrl => vec![Key::KEY_LEFTCTRL, Key::KEY_RIGHTCTRL],
            Self::Alt if modifiers.alt => vec![Key::KEY_LEFTALT, Key::KEY_RIGHTALT],
            _ => Vec::new(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_hotkeys() {
        let bindings = HotkeyBindings::from_config(&HotkeyConfig::default()).unwrap();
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
    fn rejects_unknown_hotkey() {
        assert!(HotkeyBinding::parse("Ctrl+Alt+Delete").is_err());
    }
}
