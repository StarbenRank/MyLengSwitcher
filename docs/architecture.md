# Architecture

MySwitcher is an offline keyboard-layout auto-switcher for Linux (ru↔en). It
captures keyboard input, decides when a typed token was entered in the wrong
layout, and replaces it by injecting backspaces and the corrected text through
the platform backend. No network services are used.

## Workspace layout

| Crate | Responsibility |
|-------|----------------|
| `myswitcher-core` | Decision engine, keyboard layout mapping, lexicons, pair dictionary, noise gate, typo/case/yo helpers, learning store, tiny neural assist, user rules |
| `myswitcher-platform` | Platform abstraction: X11 RECORD/XTest, evdev capture, uinput injection, compositor layout switching (KDE, GNOME, Sway, Hyprland), window identity, clipboard/primary selection, capability probing |
| `myswitcher-daemon` | `myswitcherd`: input loops, hotkeys, replacement orchestration, IPC server, crash recovery, watchdog, layout sync, stats, notifications, sounds |
| `myswitcher-gui` | `myswitcher-gui`: egui/GTK tray application, settings editor, diagnostics, onboarding, autostart helpers |
| `myswitcher-cli` | `myswitcher`: IPC client and `doctor` diagnostics |
| `myswitcher-config` | Configuration schema, defaults, validation, XDG/portable path resolution, atomic merge-save |
| `myswitcher-ipc` | JSON request/response protocol over a Unix stream socket shared by daemon, GUI and CLI |

## Runtime data flow

1. **Input capture.** On X11, `myswitcher-platform` reads key events through
   the X11 RECORD extension and injects through XTest. On Wayland and other
   evdev setups, the daemon reads keyboard (and, for click boundaries/gestures,
   pointer) devices from `/dev/input` through `evdev`. The default capture mode
   is passive (`backend.capture_mode = "passive"`); grab mode is opt-in and is
   required for the experimental mid-word feature.
2. **Token buffering.** Captured key events are mapped through the ru↔en key
   tables and accumulated into the current word/token. Word boundaries,
   navigation keys, mouse clicks, and (on X11) window switches reset the buffer.
   Hotkey gestures (DoubleShift, optional SingleShift, convert-selection,
   toggle auto-switch, layout chord) are recognized from the same stream.
3. **Decision engine (`myswitcher-core`).** On a word boundary or explicit
   conversion request, the engine:
   - applies exceptions (words, abbreviations, apps, user rules) and the noise
     gate for likely non-language input;
   - looks up candidates in the ru/en frequency dictionaries, the generated
     pair dictionary, and typo/yo/case tables;
   - scores candidates using dictionary frequencies, layout confidence,
     pair-dictionary bonuses, learning data, and the optional tiny neural model;
   - applies strict/pair-only policy when configured, or the clean pure-relayout
     path for manual selection gestures.
   The engine is deterministic and side-effect free apart from explicit learning
   updates; it is exercised by unit and regression suites without touching real
   devices.
4. **Replacement (`myswitcher-daemon`).** When a replacement is allowed, the
   daemon deletes the differing tail (common-prefix optimization) and types the
   replacement in the target layout. For automatic replacements the daemon
   confirms the layout switch through the compositor adapter, polling until the
   configured deadline with retries, and drives injection delays from timings or
   per-app profiles. Manual gestures retype the last word or the current
   selection using the same replacement layer.
5. **State and feedback.** Counters and errors are kept in memory and persisted
   as stats/crash state; optional sounds and desktop notifications are triggered
   here. The daemon exposes status and control commands over its Unix socket,
   registers a single-instance lock, and supports systemd `sd_notify`
   watchdog heartbeats.
6. **Clients.** The GUI and CLI connect to the daemon socket for status, stats,
   config reload, toggles, user rules, selection conversion and shutdown. The
   GUI edits `config.toml` through validated merge-save and asks the daemon to
   reload; daemon-restart-only fields (`backend.*`, `dictionaries.*`,
   `debug.*`) are flagged in the interface.

## Platform support

- **X11:** X11 RECORD capture, XTest injection, EWMH active-window identity,
  focus-change handling, `setxkbmap`/XKB layout switching.
- **KDE Plasma Wayland:** KWin D-Bus layout service, evdev capture/uinput
  injection, active-window tracking via `org_kde_plasma_window_management`.
- **GNOME Wayland:** gsettings layout switching, evdev capture/uinput.
- **Sway / Hyprland:** IPC layout switching by layout name, evdev/uinput.
- **Generic Wayland:** evdev capture works; layout switching and window identity
  depend on what the compositor advertises. See `docs/known-limitations.md`.

## Configuration and files

- **System config:** `~/.config/myswitcher/config.toml` (template:
  `assets/default-config.toml`; unknown sections are ignored).
- **Data dir:** `~/.local/share/myswitcher/` — `learning.json`,
  `tiny_model.json`, `ml_feedback.json`, `user_rules.json`.
- **State dir:** `~/.local/state/myswitcher/` — `myswitcherd.sock` (and its
  lock), `stats.json`, `crash_state.json`, `gui_state.toml`, `logs/`.
- **Portable mode:** setting `MYSWITCHER_PORTABLE_ROOT=<root>` relocates all of
  the above under `<root>/.myswitcher-portable/{config,data,state}`.
- **Dictionaries:** searched via `dictionaries.dict_path`, then
  `$MYSWITCHER_DICT_DIR`, then ancestors of the working directory and the
  executable, then `/usr/share/myswitcher/dictionaries`. Without external
  dictionaries the engine falls back to a small built-in lexicon.

## Dictionary artifacts and generation chain

The shipped files in `dictionaries/` are data artifacts, not compiled code:

- `en_dict.json` — English frequency word table derived from FrequencyWords
  `content/2016/en/en_50k.txt` (OpenSubtitles 2016 via OPUS, CC BY-SA 4.0),
  converted to JSON weights; metadata records `"source": "en_words_raw.txt"`
  and `"created_by": "convert_dictionaries.py"`.
- `ru_dict.json` — Russian frequency table derived from `hingston/russian`
  `50000-russian-words-cyrillic-only.txt` (University of Leeds Corpus
  `internet-ru.num`, CC BY 2.5), filtered and extended with generated v1 verb
  and v2 noun/adjective word forms; metadata records
  `"source": "ru_words_raw.txt"`, `"created_by": "convert_dictionaries.py"`,
  and generation by `scripts/build_ru_wordforms.py` (`d3-wordforms-v2`) from
  `dictionaries/ru_dict.lemma-snapshot.json` plus one curated extra lemma in
  `dictionaries/ru_lemmas_extra.json`.
- `ru_dict.bin` — compact binary word table generated from `ru_dict.json`.
- `pairs_ru_en.bin` — ru↔en lemma pair dictionary generated by
  `scripts/build_pair_dictionary.py` from the JSON dictionaries.
- `yofikator.json` — curated ё-restoration table keyed to `ru_dict.json`.

The raw converter input filenames in metadata (`ru_words_raw.txt`,
`en_words_raw.txt`) and `convert_dictionaries.py` are not present in this
repository; their upstream sources are the FrequencyWords and `hingston/russian`
lists identified above. The generation scripts are
`scripts/build_ru_wordforms.py` and `scripts/build_pair_dictionary.py`. See
[NOTICE](../NOTICE) for full attribution, source URLs, modifications and
applicable licenses.
