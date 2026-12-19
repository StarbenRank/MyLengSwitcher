# Changelog

All notable changes to MySwitcher are documented in this file.

## [0.1.0] - 2026-12-20

Initial public release.

### Added

- Offline ru↔en keyboard layout auto-switcher for Linux that detects
  wrong-layout typing and converts text in place, with no network access,
  telemetry, or crash reporting.
- Decision engine with frequency dictionaries, a ru↔en pair dictionary,
  scoring, typo autocorrect, ё-restoration, case transfer, a noise gate,
  learning from manual corrections, and a small on-device neural assist.
- Bundled ru/en JSON frequency dictionaries plus compact `ru_dict.bin` and
  generated `pairs_ru_en.bin` tables, with a built-in 100-word fallback when
  dictionaries are absent.
- Dictionary provenance and licenses documented in `NOTICE`: English frequency
  data from FrequencyWords/OpenSubtitles 2016 (CC BY-SA 4.0), Russian frequency
  data from `hingston/russian` / University of Leeds Corpus (CC BY 2.5).
- Manual actions: DoubleShift last-word conversion, optional Single Shift
  conversion (off by default), `Ctrl+Pause` selection conversion, `Ctrl+Shift+Space`
  auto-switch toggle, and `Alt+Shift` layout switching.
- Desktop integration: egui tray application with a settings window
  (feature toggles, exceptions, user rules, advanced config editor,
  diagnostics, onboarding), desktop notifications, switch sounds, XDG GUI
  autostart, and a single-instance GUI.
- Input backends for X11 (RECORD + XTest), KDE Plasma Wayland (KWin DBus),
  GNOME Wayland (gsettings), Sway (`swaymsg`), Hyprland (`hyprctl`), and evdev,
  with layout-switch verification and retries.
- CLI client (`myswitcher status / stats / doctor / convert-token /
  toggle-auto / user-rule-* / reload / shutdown`), Unix-socket JSON IPC,
  per-app timing profiles, crash recovery, and portable mode via
  `run-myswitcher.sh`.
- Installer (`install.sh`) with system-wide artifacts, systemd user service,
  udev rules, and a privileged Full Access Setup helper with input validation
  and conservative systemd hardening.
- Uninstaller (`uninstall.sh`) that removes installed files, udev/uinput setup,
  `myswitcher` group membership and per-user config/state/data/autostart, with
  `--yes` and `--dry-run` modes.
- Automated tests, clippy gate, release build, and GitHub Actions CI.
