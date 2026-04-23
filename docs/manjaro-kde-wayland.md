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
- if full-access devices are missing, daemon auto-falls back to `degraded/kde-dbus` layout-only mode

### Full Access Installed Mode

Recommended flow:

1. Launch `MySwitcher.desktop`
2. Open `Settings -> Full Access Setup`
3. Click `One-click full access setup`
4. Re-login if prompted
5. Keep `Autostart` enabled if you want `myswitcherd.service` to start with the session

The same setup can be executed manually with:

```bash
pkexec ./scripts/install-udev-polkit.sh --full-access
```

That path installs udev rules, configures/loads `uinput`, ensures the account is in group `myswitcher`, switches backend mode to `evdev`, installs clipboard tools for selected-text conversion when possible, and prepares the user service path.

That enables `evdev/kde-dbus` full mode:

- global capture
- safe reinjection
- auto conversion on supported paths
- KDE-aware layout switching

## Honest Limitation

KDE DBus alone does not grant a universal Wayland keylogger hook. Full automation on Wayland still requires the evdev/uinput path.
