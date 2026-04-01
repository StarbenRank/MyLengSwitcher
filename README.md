# MySwitcher

Offline Linux keyboard-layout switcher for `ru_RU` / `en_US`, built as a Rust workspace and hardened around real X11/Wayland constraints instead of pretending generic Wayland support exists.

## What Is Implemented

- Hybrid decision engine in `myswitcher-core`
  - dictionary weight
  - n-gram score
  - script heuristics
  - technical-token / unsafe-context blocking
  - local learning store
  - tiny local neural assist layer with bounded feedback storage
  - explainable decision breakdown in CLI/IPC output
- Runtime hardening
  - crash recovery with atomic writes
  - backend health checks
  - injection suppression window
  - bounded local persistence for learning + tiny model
- Honest Linux backend model
  - X11 layout control through XKB API with `setxkbmap` fallback
  - KDE Plasma Wayland path through `org.kde.keyboard` DBus (`qdbus6` / `gdbus`)
  - Sway / Hyprland command-based degraded layout switching
  - generic Wayland exposed as degraded/manual-only instead of fake “full support”
- Portable launch flow
  - `MySwitcher.desktop` no longer contains machine-specific absolute paths
  - `run-myswitcher.sh` resolves its own directory and exports `MYSWITCHER_PORTABLE_ROOT`
  - portable state lives under `.myswitcher-portable/`
- Diagnostics
  - `myswitcher doctor`
  - daemon status includes backend capability matrix
  - GUI shows support level, clipboard availability, portable/full mode and backend notes

## Support Matrix

| Environment | Support | Notes |
| --- | --- | --- |
| X11 | full | XKB layout query/switch, active-window capability, optional evdev full path |
| KDE Plasma Wayland + `qdbus6`/`gdbus` | partial | layout awareness/switching works; full automation still needs evdev/uinput |
| KDE Plasma Wayland + evdev/uinput | full | primary target path for Manjaro/Arch |
| Sway / Hyprland | partial | compositor-specific layout switching only |
| Generic Wayland | manual only | no fake global hook claims |

Full details: [runtime-matrix.md](/home/maxpc/Документы/MySwitcher/docs/runtime-matrix.md)

## Build

```bash
cargo build --workspace --release
```

## Portable Desktop Mode

After the binaries exist, launch by double-clicking [MySwitcher.desktop](/home/maxpc/Документы/MySwitcher/MySwitcher.desktop) or running:

```bash
./run-myswitcher.sh
```

The launcher searches for `myswitcher-gui` in:

1. `bin/`
2. `target/release/`
3. `target/debug/`
4. `/usr/bin/`

Portable-mode details: [portable-mode.md](/home/maxpc/Документы/MySwitcher/docs/portable-mode.md)

## Full Access Installed Mode

Portable mode starts the GUI and diagnostics, but full global auto-switching still requires input-device access.

The intended path is now:

1. Launch `MySwitcher.desktop`
2. Open `Settings -> Full Access Setup`
3. Click `Enable full access path`
4. Re-login if the GUI says the `myswitcher` group is configured but the current session still needs it
5. Leave `Autostart` enabled if you want the daemon to start with your session

The GUI runs the privileged setup script for you. If you prefer the terminal, use:

```bash
pkexec ./scripts/install-udev-polkit.sh --full-access
```

That installs udev rules, adds the account to the `myswitcher` group, and installs clipboard tooling for selected-text conversion. Then re-login so the new group membership becomes effective. The GUI will enable the user service automatically when it can, or you can do it manually with `systemctl --user enable --now myswitcherd.service`.

## CLI

```bash
# local decision engine
cargo run -p myswitcher-cli -- convert-token ghbdtn --local

# daemon status + backend diagnostics
cargo run -p myswitcher-cli -- status

# local environment doctor (works without daemon)
cargo run -p myswitcher-cli -- doctor
```

## Config

A sample config is provided at [default-config.toml](/home/maxpc/Документы/MySwitcher/assets/default-config.toml).

Runtime files are stored locally only:

- portable mode: `.myswitcher-portable/{config,data,state}`
- installed mode: XDG config/data/state directories from `ProjectDirs`

Created files include:

- `config.toml`
- `learning.json`
- `stats.json`
- `crash_state.json`
- `tiny_model.json`
- `ml_feedback.json`

## Targeted KDE Wayland Path

Focused notes for the primary user environment are here: [manjaro-kde-wayland.md](/home/maxpc/Документы/MySwitcher/docs/manjaro-kde-wayland.md)

## Verification

The workspace is expected to pass:

```bash
cargo check --workspace
cargo test -p myswitcher-core
cargo test -p myswitcher-platform
cargo test -p myswitcher-daemon
```

## Important Limitation

Generic Wayland does not expose a universal, trustworthy global key hook. MySwitcher reports that limitation explicitly and falls back to manual/degraded modes instead of simulating support.
