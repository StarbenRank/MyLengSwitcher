# Runtime Matrix

## Support Levels

- `full`: global input capture + safe injection + layout awareness/switching
- `partial`: layout awareness/switching works, but global hooks or injection are limited
- `manual only`: app starts, diagnostics work, manual helpers may work, but no honest global automation
- `unsupported`: environment does not expose the required primitives

## Matrix

| Environment | Backend | Support | What Works | Notes |
| --- | --- | --- | --- | --- |
| X11 | `x11-xkb` | full | layout query, layout switch, active window info | uses XKB API with `setxkbmap` fallback |
| X11 + evdev/uinput | `evdev/x11-xkb` | full | capture, injection, auto replace, layout sync | recommended for full daemon mode |
| KDE Plasma Wayland + `qdbus6`/`gdbus` | `kde-dbus` | partial | layout query, layout switch, GUI diagnostics | honest Wayland limitation: DBus does not provide a generic global key hook |
| KDE Plasma Wayland + evdev/uinput | `evdev/kde-dbus` | full | capture, injection, auto replace, KDE layout sync | first-class target path for Manjaro/Arch KDE |
| Sway + `swaymsg` | `sway-ipc` | partial | layout switch | no fake claim about universal input capture |
| Hyprland + `hyprctl` | `hyprland-ipc` | partial | layout switch | no fake claim about universal input capture |
| Generic Wayland | `wayland-generic` | manual only | GUI/CLI/portable mode, local diagnostics | no trustworthy global hook without compositor/plugin integration |
| Headless / no GUI session | `stdin-demo` / `evdev/headless` | partial | CLI/demo/testing | not a desktop auto-switch scenario |

When `backend.mode = "evdev"` but full device access is missing, MySwitcher now auto-falls back to a layout-only backend (`degraded/*`) instead of aborting daemon startup.

## Clipboard / Selected Text

- Selected-text conversion is available only when one of these backends exists: `xclip`, `xsel`, or `wl-copy` + `wl-paste`.
- If none of them are present, MySwitcher still starts and reports that selected-text conversion is unavailable instead of failing at startup.
- The GUI `Full Access Setup` card can install clipboard tools on supported distributions instead of forcing a manual package step.

## KDE Plasma Wayland Priority

The project treats `Manjaro/Arch + KDE Plasma Wayland + qdbus6` as the primary non-X11 Wayland path:

1. `kde-dbus` is used for layout awareness/switching.
2. `evdev + uinput` upgrades KDE Wayland from partial support to full support.
3. If `/dev/input` or `/dev/uinput` access is missing, the app stays usable in degraded mode and explains why.
4. The intended setup path is GUI-driven: enable full access, re-login if group membership was just granted, then leave the user service enabled for autostart.
