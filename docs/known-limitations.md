# Known limitations

This page lists current, verified limitations of MySwitcher. Configuration
defaults are described in `README.md` and `assets/default-config.toml`.

## Platform and compositor behavior

- **Active-window identity.** On X11, the active window comes from the EWMH
  `_NET_ACTIVE_WINDOW` property. On Wayland, a watcher uses
  `zwlr_foreign_toplevel_manager_v1` (wlroots) or falls back to
  `org_kde_plasma_window_management` (KWin). When neither is available,
  window-based guards and `exceptions.apps` cannot be applied; `myswitcher
  doctor` and daemon status report this capability as unavailable.
- **Focus-change reset is X11-only.** On Wayland the word buffer resets on mouse
  clicks and navigation keys, but not on window switches.
  `features.switch_to_en_on_focus` is likewise X11-only.
- **Wayland layout switching is compositor-specific.** Supported adapters are
  KDE Plasma (D-Bus), GNOME (gsettings), Sway and Hyprland (IPC). Other
  compositors may capture and inject input via evdev/uinput but cannot switch
  layouts unless their API is supported; diagnostics report the missing
  capability.
- **Grab vs passive capture.** The default `backend.capture_mode = "passive"`
  observes events without grabbing the keyboard. The experimental mid-word
  feature requires grab mode; both `features.midword_enabled` and
  `features.midword_shadow` default to `false`.
- **Pointer coverage.** udev rules installed by Full Access Setup cover keyboards,
  mice and touchpads (`ID_INPUT_TOUCHPAD` plus name fallbacks) for click
  boundaries and selection gestures, so the passive input reader can open those
  device nodes.
- **Clipboard/selection conversion.** Convert Selection temporarily swaps the
  primary selection/clipboard and restores it. Clipboard managers (e.g. Klipper)
  may retain the temporary content in their history. It also requires an
  available clipboard tool (`xclip`/`xsel` or `wl-clipboard`).
- **Terminal and editor guards.** Application/window-class exceptions and
  terminal guards rely on the window identity described above; without it they
  are disabled. Manual conversion has a separate opt-in for terminals
  (`general.allow_manual_in_terminal`).
- **Password fields are not detected.** The password-field guard is inert on
  the supported backends: field classification never reports a password field,
  so the guard cannot fire. Add password-manager window classes/app IDs to
  `backend.excluded_window_classes` and/or disable auto-switch while entering
  passwords.

## Language and dictionary scope

- **Only ru↔en pairs.** Other layout pairs are not supported.
- **Dictionary coverage and quality.** Automatic corrections depend on the
  bundled frequency and pair dictionaries. Without them the engine falls back to
  a small built-in lexicon and quality drops sharply. Rare words, slang,
  proper nouns, abbreviations, and mixed-language text may be misclassified;
  use exceptions and user rules for recurring cases.
- **Dictionary provenance and licenses.** The English frequency dictionary is
  derived from FrequencyWords `content/2016/en/en_50k.txt` (OpenSubtitles 2016
  via OPUS, CC BY-SA 4.0). The Russian dictionary is derived from
  `hingston/russian` `50000-russian-words-cyrillic-only.txt` (University of
  Leeds Corpus `internet-ru.num`, CC BY 2.5) and extended with
  project-generated word forms. The original converter inputs named in JSON
  metadata (`en_words_raw.txt`/`ru_words_raw.txt`, `convert_dictionaries.py`)
  are not shipped; generation scripts are `scripts/build_ru_wordforms.py` and
  `scripts/build_pair_dictionary.py`. Attribution, source URLs, modifications
  and license details are in [NOTICE](../NOTICE).
- **Single Shift is optional and approximate.** `features.singleshift` defaults
  to `false`; its interaction window with DoubleShift is handled by
  `features.singleshift_window_ms`.
- **Learning and tiny-NN are heuristic.** Learning entries and the optional
  small neural model adapt to local corrections but can be wrong on unusual
  input; both are bounded in size and can be disabled in config.

## Operational limitations

- **Input access requires privileges.** evdev capture and uinput injection need
  access to `/dev/input` and `/dev/uinput`, granted by udev rules and membership
  in the `myswitcher` group, and a re-login after setup.
- **Desktop session dependency.** Layout query/switch and D-Bus notifications
  need an active desktop session and supported compositor tools. The daemon's
  systemd user unit is tied to `graphical-session.target`.
- **Config reload scope.** `backend.*`, `dictionaries.*` and `debug.*` changes
  require a daemon restart; the GUI shows a restart badge.
- **No auto-update, release channels, or telemetry.** Updates are manual via
  rebuilding/installing from source.
