# Contributing to MySwitcher

Thank you for your interest in MySwitcher, an offline keyboard layout
auto-switcher for Linux (ru↔en). Contributions of bug fixes, documentation,
tests, and platform support improvements are welcome.

Repository: <https://github.com/StarbenRank/MyLengSwitcher>

## Prerequisites

- Rust toolchain — the repository pins `1.100.1` via `rust-toolchain.toml`
  (the workspace `rust-version` is `1.89`).
- GTK3 and libappindicator3 development packages for the GUI crate.
- On Debian/Ubuntu: `build-essential pkg-config libgtk-3-dev
  libayatana-appindicator3-dev libxkbcommon-dev libwayland-dev`.
- Optional clipboard tools for manual testing: `xclip`, `xsel`, or
  `wl-clipboard`.

## Build, test and lint

Run these commands from the repository root:

```bash
cargo build --release --workspace
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

Tests are headless unit/integration tests and do not require a running desktop
session, daemon, or display server. The `--all-features` flag enables the
core `test-lexicon` fixture tests; plain `cargo test --workspace` skips those
integration binaries.

Do not leave new compiler or clippy warnings. Run the release build after
changes that affect binaries or packaging.

## Repository layout

MySwitcher is a seven-crate Rust workspace:

| Crate | Purpose |
|-------|---------|
| `crates/myswitcher-core` | Decision engine, pair dictionary, lexicon, scoring, tiny NN |
| `crates/myswitcher-platform` | X11, Wayland, evdev, clipboard, capabilities |
| `crates/myswitcher-daemon` | Background service, input loops, hotkeys, sounds, notifications |
| `crates/myswitcher-gui` | egui tray application |
| `crates/myswitcher-cli` | Command-line client and `doctor` diagnostics |
| `crates/myswitcher-config` | Configuration management and validation |
| `crates/myswitcher-ipc` | Daemon ↔ GUI/CLI Unix-socket JSON IPC |

Other top-level directories: `dictionaries/` (runtime data), `scripts/`
(dictionary generators and setup helpers), `packaging/` (Debian/RPM metadata),
`systemd/` (user service and udev rules), `assets/` (default config, icon,
sound, desktop entry), and `docs/`.

## Pull request expectations

- Keep changes focused; add or update tests for behavior changes.
- Never weaken, delete, or skip existing tests to make a change pass.
- Preserve the offline and privacy invariants: the config validator must keep
  rejecting `privacy.offline_only = false` and `privacy.telemetry_enabled = true`,
  and no telemetry or network dependency may be introduced.
- Keep `assets/default-config.toml` in sync with `AppConfig::default()` and
  update `README.md` when configuration fields or user-visible behavior change.
- Do not commit personal paths, secrets, or sensitive logs.
- Keep changes consistent with the surrounding code style and comment
  language.
- By submitting a pull request you agree that your contribution is licensed
  under the project's MIT License (see [LICENSE](LICENSE)). Bundled dictionary
  data files remain under the third-party licenses documented in
  [NOTICE](NOTICE).

Pull requests should describe what changed and why, list the checks you ran
(tests, clippy, release build), and mention any platform-specific testing
performed.
