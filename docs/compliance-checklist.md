# Compliance Checklist

This document re-checks the current repository against `task.txt` and labels each area as:

- `implemented`
- `partial`
- `not yet complete`

## Implemented

- Offline-only runtime model.
- Rust workspace split into core engine, config, IPC, platform layer, daemon, CLI, and GUI.
- Local dictionaries, local rules, local typo fixes, local yo-fication, and local learning store.
- Automatic last-word correction in the current daemon MVP path.
- Local manual token conversion through CLI and GUI.
- Exception lists for apps, words, and abbreviations.
- Desktop GUI for settings management.
- Desktop GUI for `systemd --user` service installation, start/stop/restart, and autostart enable/disable.
- Desktop GUI for launcher installation into the app menu and as a desktop shortcut.
- Arch packaging assets, systemd user unit, `.desktop` entry, icon, default config, and user/developer documentation.
- Core engine tests, benchmark helper scripts, and basic replay tooling.

## Partial

- Global low-latency Linux input capture and correction transport are scaffolded but not yet fully
  implemented end-to-end for all sessions.
- Wayland support is backend-oriented and architecture-correct, but compositor-specific production
  parity is not finished.
- Tray support exists at the bootstrap layer, but it is not yet a full operational tray menu with
  the same breadth as the main settings window.
- Hotkeys are configurable in the GUI and config, but the real global hotkey transport path is not
  yet complete.
- Statistics and daemon state are exposed, but long-term historical analytics remain minimal.
- Import/export configuration is implemented in the GUI, but there is no native file picker yet.

## Not Yet Complete

- Full Caramba-level correction parity for selected-text conversion at the Linux desktop-global level.
- SingleShift / DoubleShift interaction semantics.
- Full real-world active-application and secure-field detection across X11 and Wayland.
- Production-complete `evdev + uinput` backend with safe reinjection suppression and full device handling.
- Rich false-positive protection based on live app/window metadata for all Linux desktop stacks.
- Full crash recovery and backend failover behavior for the low-level transport path.

## Practical Summary

The repository is now a usable desktop-managed application with:

- a native GUI;
- icon-based launch support;
- daemon autostart control;
- service lifecycle control;
- configuration editing;
- packaging for Arch-based systems.

The main remaining gap versus the original task is not desktop management anymore. It is the
low-level Linux-wide input backend needed for true production parity across X11 and Wayland.

