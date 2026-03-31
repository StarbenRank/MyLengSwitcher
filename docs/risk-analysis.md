# Risk Analysis

## Primary platform risks

### Wayland global input restrictions

Risk:
Wayland intentionally prevents generic global key interception and synthetic input for security.

Impact:
No single unprivileged implementation can match X11-style full-session behavior everywhere.

Mitigation:

- treat Wayland support as backend-specific, not generic;
- use privileged `evdev` plus `uinput` for compositor-agnostic full-session mode;
- add compositor-specific layout-control adapters for sway, Hyprland, GNOME, and KDE;
- keep IM-integration as a future complementary path for text-entry widgets.

### Layout drift

Risk:
The daemon's assumed active layout may diverge from the desktop's actual layout.

Impact:
Injected fixes can be typed in the wrong layout.

Mitigation:

- query layout state before injection when backend supports it;
- keep a monotonic layout state in the daemon;
- expose a manual resync hotkey;
- demote to manual mode after repeated switch failures.

### False positives in technical text

Risk:
Shell commands, URLs, code identifiers, file paths, or flags can resemble real words.

Impact:
Auto-correction becomes hostile in terminals and IDEs.

Mitigation:

- require a confidence margin, not just a best score;
- detect technical token shapes before language scoring;
- keep per-app exclusions and a terminal-safe profile;
- default to skip when evidence is ambiguous.

### Injection loops

Risk:
A daemon that captures and re-injects keys can accidentally observe its own injected events.

Impact:
Repeated corrections, duplicated characters, or runaway loops.

Mitigation:

- tag injected-device identity when using `uinput`;
- ignore events originating from the virtual device;
- use short suppression windows after successful injections.

### Privileged access to `/dev/input`

Risk:
The broadest Linux support requires access to sensitive input devices.

Impact:
Installation complexity and higher security scrutiny.

Mitigation:

- use a dedicated group instead of permanent root;
- install narrow udev rules only for keyboard-class devices and `/dev/uinput`;
- document least-privilege setup;
- keep an unprivileged X11 mode for users who reject `evdev` access.

## Reliability risks

### Crash during active correction

Risk:
The daemon dies between delete and retype phases.

Mitigation:

- keep the correction transaction minimal;
- switch to manual mode after backend instability;
- persist crash markers and surface them in stats;
- log enough context for post-mortem debugging without storing user text.

### Multi-seat and multiple keyboards

Risk:
Several physical keyboards or seats can emit interleaved events.

Mitigation:

- keep per-device state;
- aggregate only the devices explicitly selected in config;
- expose device IDs in the GUI and CLI.

### Secure fields

Risk:
Password widgets and secret prompts should never be observed or corrected.

Mitigation:

- skip correction for known secure contexts when session APIs expose them;
- allow a hard global bypass hotkey;
- support app-level exclusions by executable, window class, or app ID.

## Product risks

### "Caramba parity" expectation on Linux

Risk:
Some Windows behavior has no exact Linux equivalent across every compositor and toolkit.

Mitigation:

- document exact support levels by backend;
- design for graceful degradation instead of pretending universality;
- keep the engine and product surface strong even when one backend is unavailable.

### GUI tray fragmentation

Risk:
System tray behavior is inconsistent across GNOME, KDE, and wlroots desktops.

Mitigation:

- build the settings app independently from the tray;
- treat tray support as opportunistic via status notifier integration;
- keep full control available through the GUI and CLI even without a tray host.

