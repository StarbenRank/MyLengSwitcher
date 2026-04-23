# Portable Mode

## Goal

Portable mode is for moving the project folder or a prepared bundle to another compatible Linux PC and launching MySwitcher by double-clicking `MySwitcher.desktop`, without editing absolute paths.

## Launch Flow

1. `MySwitcher.desktop` resolves its own location through `%k`.
2. It calls `run-myswitcher.sh`.
3. `run-myswitcher.sh` sets `MYSWITCHER_PORTABLE_ROOT` to the bundle directory.
4. GUI/daemon/config use that root and store runtime data under `.myswitcher-portable/`.

## Expected Bundle Layout

```text
MySwitcher/
├── MySwitcher.desktop
├── run-myswitcher.sh
├── bin/                     # optional portable binaries
├── target/release/          # dev build fallback
├── assets/
├── dictionaries/
├── scripts/
├── systemd/
└── .myswitcher-portable/
    ├── config/
    ├── data/
    └── state/
```

## Binary Discovery

The launcher searches in this order:

1. `bin/myswitcher-gui`
2. `target/release/myswitcher-gui`
3. `target/debug/myswitcher-gui`
4. `/usr/bin/myswitcher-gui`

## Portable vs Full Access

- Portable desktop mode: GUI + diagnostics + manual helpers + honest degraded status.
- Full access installed mode: add udev rules, ensure `/dev/input` and `/dev/uinput` access, optionally install the user service, then `evdev` full mode becomes available.
- If `evdev` is configured but device access is still missing, daemon now auto-starts in layout-only `degraded/*` mode instead of failing.

## First Full-Access Step

Use `Settings -> Full Access Setup -> One-click full access setup`, or run the same privileged script manually:

```bash
pkexec ./scripts/install-udev-polkit.sh --full-access
```

That setup path:

- installs udev rules for `/dev/input` and `/dev/uinput`
- ensures `uinput` kernel module autoload (`/etc/modules-load.d/myswitcher-uinput.conf`) and tries to load it immediately
- adds the current account to the `myswitcher` group
- switches backend mode to `evdev` from GUI automatically
- installs `wl-clipboard` and `xclip` by default when a supported package manager is present
- enables the user service from the GUI when the session is ready for it

Then re-login so the `myswitcher` group membership becomes effective.
