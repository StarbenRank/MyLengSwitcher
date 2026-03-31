# Implementation Plan

## Phase 0: bootstrap

- Create the Rust workspace and crate boundaries.
- Define the config schema, IPC protocol, and repository conventions.
- Add Arch packaging, user service, desktop entry, and default config.

## Phase 1: engine

- Implement keyboard-position remap between US and Russian layouts.
- Add frequency lexicons and n-gram scoring.
- Add heuristics for technical tokens and unsafe contexts.
- Add case-fix, typo-fix, yo-fication, and user learning.
- Cover the decision engine with unit and integration tests.

## Phase 2: daemon MVP

- Add a daemon that maintains a word buffer and triggers decisions on word boundaries.
- Implement manual conversion of the last token and explicit token conversion.
- Add a demo backend for deterministic testing and replay.
- Record structured stats and debug traces.

## Phase 3: platform adapters

- Implement Linux-wide backend selection.
- Add `evdev` capture and virtual keyboard injection.
- Add X11 layout control and window inspection.
- Add Wayland layout adapters for sway, Hyprland, GNOME, and KDE where practical.
- Introduce fail-safe mode transitions and backend health checks.

## Phase 4: operator surfaces

- Add CLI operations over IPC.
- Add a native GUI for settings, exclusions, logs, and stats.
- Add tray bootstrap and quick actions.

## Phase 5: packaging and deployment

- Finalize systemd user service.
- Add Arch `PKGBUILD`.
- Add install notes for udev rules and optional capabilities.
- Document build and runtime prerequisites.

## Phase 6: hardening

- Add regression tests for false positives in terminal-like tokens.
- Add replay fixtures for fast-typing scenarios.
- Add benchmark scripts for hot-path scoring.
- Audit crash safety and downgrade behavior.

