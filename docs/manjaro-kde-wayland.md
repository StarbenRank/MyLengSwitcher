# Manjaro KDE Plasma Wayland

This is the primary target environment for the current implementation.

## Expected Environment

- Manjaro / Arch Linux
- KDE Plasma session
- Wayland
- `qdbus6` available
- keyboard layouts `us` and `ru` configured in KDE

## What MySwitcher Uses

- `org.kde.keyboard` DBus service for querying/switching layout
- `evdev + uinput` for full capture/injection when device access is granted
- clipboard backend only if `xclip`, `xsel`, or `wl-copy` + `wl-paste` exist

## Practical Modes

### Portable Desktop Mode

- GUI launches by double-clicking `MySwitcher.desktop`
- KDE layout diagnostics work
- backend capability state is visible in GUI/CLI
- no crash on missing clipboard tools or missing `/dev/uinput`

### Full Access Installed Mode

- install udev rules
- ensure user is in group `myswitcher`
- re-login
- optionally install the user service from the GUI

That enables `evdev/kde-dbus` full mode:

- global capture
- safe reinjection
- auto conversion on supported paths
- KDE-aware layout switching

## Honest Limitation

KDE DBus alone does not grant a universal Wayland keylogger hook. Full automation on Wayland still requires the evdev/uinput path.
