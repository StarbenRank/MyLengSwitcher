# User Guide

## Quick start

1. Build the workspace with `cargo build --workspace`.
2. Start `myswitcher-gui`.
3. In the GUI, install the user service and apply autostart if you want the daemon to start on login.
4. In the GUI, install the menu launcher or the desktop shortcut if you want to launch the app from an icon.
5. Use the settings window to edit exclusions, hotkeys, debug level, and daemon options.

## Demo mode

To validate the last-word correction pipeline without low-level device access:

```bash
printf 'ghbdtn world\n' | cargo run -p myswitcher-daemon -- --mode stdin-demo
```

## Manual conversion

```bash
cargo run -p myswitcher-cli -- convert-token ghbdtn --local
```

## Service installation

You can now do this directly from the GUI:

- `Install User Service`
- `Apply Autostart`
- `Start`

Manual terminal flow still works if you prefer:

```bash
mkdir -p ~/.config/systemd/user
cp systemd/myswitcherd.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now myswitcherd
```

## Desktop launch

After opening `myswitcher-gui`, use:

- `Install Menu Launcher` to add MySwitcher to the application menu
- `Install Desktop Shortcut` to create a clickable desktop icon

When installed from the Arch package, the `.desktop` file and icon are installed system-wide.
When running from source, the GUI creates user-local launcher files pointing to the current GUI
binary.

## Notes

- Use app exclusions for terminals, games, remote desktops, and editors where automation is too risky.
- Prefer the `evdev` plus `uinput` path if you need broad session coverage under Wayland.
- Wayland support remains backend-specific because Linux desktop stacks do not expose one generic
  safe interception API.
- On some desktops, especially GNOME, a newly created desktop shortcut may need to be marked as
  trusted by the shell before double-click launch is allowed.

