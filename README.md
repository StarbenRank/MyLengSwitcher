# MySwitcher

MySwitcher is a Linux-first, offline keyboard layout auto-switcher for `ru_RU` and `en_US`.
The repository is organized as a Rust workspace with a low-level daemon, a language engine,
platform adapters, a desktop settings GUI, and packaging assets for Arch-based systems.

The current codebase is intentionally architecture-first:

- the language engine is implemented as a standalone crate with tests;
- the daemon, IPC, config, and packaging layers are wired as a usable baseline;
- X11/Wayland/Linux integration is designed as pluggable adapters so privileged and
  compositor-specific paths can coexist cleanly;
- no network access is required by the application at runtime.

## Workspace

- `crates/myswitcher-core`: layout mapping, scoring, heuristics, typo fixing, yo-fication,
  learning, and decision logic.
- `crates/myswitcher-config`: config loading, path resolution, and persistence helpers.
- `crates/myswitcher-ipc`: UNIX socket protocol shared by the daemon, CLI, and GUI.
- `crates/myswitcher-platform`: platform abstraction for input capture, layout control,
  text injection, and session context.
- `crates/myswitcher-daemon`: long-running service process.
- `crates/myswitcher-cli`: operational CLI and manual correction helpers.
- `crates/myswitcher-gui`: native desktop control panel for settings, service management,
  autostart, desktop launcher installation, and tray bootstrap.

## Build

```bash
cargo build --workspace
```

## Run

Daemon:

```bash
cargo run -p myswitcher-daemon -- --config assets/default-config.toml --mode stdin-demo
```

CLI example:

```bash
cargo run -p myswitcher-cli -- convert-token ghbdtn
```

GUI example:

```bash
cargo run -p myswitcher-gui
```

The GUI can install:

- a user `systemd` service for desktop-session startup;
- an application-menu launcher;
- a desktop shortcut that launches MySwitcher without a terminal.

## Documentation

- `docs/architecture.md`
- `docs/risk-analysis.md`
- `docs/implementation-plan.md`
- `docs/project-tree.md`
- `docs/known-limitations.md`
- `docs/developer-guide.md`
- `docs/compliance-checklist.md`

## Packaging

- Arch package recipe: `packaging/arch/PKGBUILD`
- User service: `systemd/myswitcherd.service`
- Desktop entry: `assets/myswitcher.desktop`
- Default configuration: `assets/default-config.toml`

## Runtime model

The practical deployment strategy is layered:

1. Use the engine locally and entirely offline.
2. Prefer privileged `evdev` plus `uinput` capture/injection when full-session correction is
   required across X11, Wayland, terminals, and non-IME apps.
3. Use compositor or desktop specific layout-control adapters on Wayland.
4. Use X11-specific adapters without elevated permissions when the session allows it.

This split is deliberate: Linux input handling is not uniform across X11 and Wayland, so
production reliability depends on separating decision logic from platform transport.
