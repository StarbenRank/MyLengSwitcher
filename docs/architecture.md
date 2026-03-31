# Architecture

## Goals

- Offline-only operation with no telemetry and no network dependencies.
- Daily-usable correction for `ru_RU` and `en_US`.
- Low latency in the hot path.
- Safe failure mode: do not lose text, do not wedge input, do not require root during normal use
  when a lower-privilege path is available.

## Topology

The repository is split into four runtime layers:

1. `myswitcher-core`
   Decision engine, layout maps, heuristics, typo correction, yo-fication, user learning.
2. `myswitcher-platform`
   Input capture, session metadata, layout control, injection, and backend selection.
3. `myswitcherd`
   Long-running orchestrator with buffering, hotkeys, stats, IPC, and fail-safe transitions.
4. `myswitcher-gui` and `myswitcher-cli`
   Operator-facing surfaces for settings, debugging, manual conversion, and service control.

## Core data flow

### Keystroke path

1. A platform backend emits a `KeyEvent`.
2. The daemon updates modifier state, hotkey state, and the current word buffer.
3. On word boundary or explicit manual correction request, the daemon builds a `DecisionContext`.
4. `myswitcher-core` evaluates the token:
   - unsafe context filter;
   - keyboard-layout positional remap;
   - language scoring;
   - typo normalization;
   - case normalization;
   - yo-fication;
   - user-learning boost;
   - threshold and false-positive guard.
5. If a correction is accepted, the daemon requests:
   - delete the previous token via backspaces;
   - switch layout if needed;
   - inject the corrected token and trailing boundary;
   - update learning and stats.

### Failure path

If layout switching or injection fails:

- the daemon records the failure;
- auto mode is downgraded to manual mode;
- hotkeys continue to work where possible;
- the current token buffer is preserved so user text is not lost.

## Engine design

The engine is rule-heavy on purpose. A purely statistical model would over-trigger in shell,
code, URLs, and identifiers. The scoring pipeline combines:

- positional keyboard remap between US and Russian layouts;
- built-in frequency lexicon for both languages;
- character n-gram scores;
- abbreviation and mixed-script penalties;
- technical-text guards for shell commands, paths, URLs, emails, identifiers, and flags;
- user-confirmed learning weights;
- explicit exception lists for apps and words.

The engine returns both an action and an explanation so the daemon and GUI can surface why
something was corrected or skipped.

## Platform strategy

### Linux-wide path

For maximal coverage, the canonical production path is:

- capture via `evdev` on `/dev/input/event*`;
- inject via `uinput`;
- manage privileges with a dedicated group and udev rules;
- run as a systemd user service.

This path is desktop-environment agnostic and works for X11, Wayland, TTYs, and games, but it
needs controlled device access.

### X11 path

On X11, a non-privileged adapter can:

- inspect active windows;
- query or set the active XKB group;
- inject corrected sequences through the X server.

This mode is useful for users who do not want `evdev` access.

### Wayland path

Wayland does not provide a universal global keylogging or synthetic text API for normal apps.
Practical support therefore uses layered adapters:

- layout control for specific compositors or desktops;
- optional privileged `evdev` capture plus `uinput` injection;
- future IM module integration for text fields that expose input-method protocols.

The design keeps these concerns isolated because no single Wayland path is universal.

## IPC

The daemon exposes a UNIX domain socket with JSON messages for:

- status;
- config reload;
- stats;
- manual conversion requests;
- exception management;
- learning reset and export.

The protocol is intentionally simple so the CLI and GUI share one transport.

## Storage

Persistent state is split into:

- `config.toml`: static user configuration;
- `learning.json`: user-confirmed correction weights;
- `stats.json`: rolling counters;
- `exceptions.toml`: excluded apps and tokens;
- `logs/`: optional debug logs.

All files live under XDG paths resolved by `myswitcher-config`.

## Safety and fail-safe behavior

- No clipboard dependency in the auto-correct path.
- Password and secure-field contexts are always excluded when detectable.
- Technical-text heuristics are evaluated before linguistic scoring.
- If the engine confidence margin is too small, it does nothing.
- If the backend becomes unhealthy, the daemon falls back to manual mode instead of continuing
  with unsafe partial automation.

## Performance notes

- Hot-path logic is allocation-light and works on borrowed slices where practical.
- The engine only scores completed tokens or explicit manual requests, not every single keypress.
- Dictionaries are static and loaded once.
- User learning is cached in memory and flushed asynchronously.

