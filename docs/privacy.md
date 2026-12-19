# Privacy

MySwitcher is designed to work entirely offline and keep all user data on the
local machine.

## Offline guarantees

- `privacy.offline_only` must remain `true` and `privacy.telemetry_enabled` must
  remain `false`; the configuration validator rejects any other values.
- There is no telemetry, analytics, crash reporting, auto-update, account
  system, CDN lookup, or network communication in the codebase.
- The application does not require network access to build, install, or run.

## Data stored locally

MySwitcher stores only the files needed for operation under standard XDG
directories (or under `<root>/.myswitcher-portable/` in portable mode):

| Location | Contents | Purpose |
|----------|----------|---------|
| `~/.config/myswitcher/config.toml` | User settings, exceptions, hotkeys, app profiles | Configuration |
| `~/.local/share/myswitcher/learning.json` | Learned word-frequency adjustments | Adaptive scoring |
| `~/.local/share/myswitcher/tiny_model.json` | Tiny neural model weights | Optional adaptive scoring |
| `~/.local/share/myswitcher/ml_feedback.json` | Bounded feedback samples for the model | Optional training |
| `~/.local/share/myswitcher/user_rules.json` | Personal forced replacements | User rules |
| `~/.local/state/myswitcher/stats.json` | Conversion/activity counters | Statistics and diagnostics |
| `~/.local/state/myswitcher/crash_state.json` | Auto-switch state restored after a crash | Crash recovery |
| `~/.local/state/myswitcher/gui_state.toml` | GUI window/page/onboarding state | GUI preferences |
| `~/.local/state/myswitcher/logs/myswitcherd.log` | Daemon log (when `debug.log_to_file` is enabled) | Troubleshooting |
| `~/.local/state/myswitcher/myswitcherd.sock` | Unix IPC socket (owner-only) | Local daemon control |

Additional temporary/cache files may be created next to these paths (for
example lock or atomic-write temp files) and removed after use. The daemon and
GUI create their directories and sensitive files with owner-only permissions
(0700 directories, 0600 files).

Learning, model training, and statistics can be disabled in configuration
(`learning.enabled`, `tiny_nn.enabled`, etc.). The "Remove All Traces" action in
the GUI stops the daemon and removes its stored state, learning, statistics and
settings after confirmation.

## Typed text, logs, and notifications

- Keystrokes are processed in memory to make layout decisions; they are not
  sent off the machine.
- Debug logging can record decision metadata and, at verbose levels
  (`debug.level = "trace"`/`"debug"`), more detail about processing. Keep
  `debug.level = "info"` (the default) or `"off"` if you do not want detailed
  logs on disk; log file writing can be disabled with `debug.log_to_file =
  false`.
- Optional desktop notifications are delivered locally over the session D-Bus
  and may display conversion information for manual actions. They are off by
  default (`notifications.enabled = false`).
- Error messages for unsupported injected characters do not include the
  character itself, and selection-conversion status banners do not echo the
  converted text.

## Clipboard and selection

Convert Selection reads the current primary selection/clipboard, injects the
converted text, and restores the previous clipboard value on a best-effort
basis. Clipboard history managers (such as Klipper) may retain the temporary
value. Selection conversion uses local clipboard tools (`xclip`, `xsel`, or
`wl-clipboard`).

## Dictionary data and licensing note

The bundled dictionaries are static local data files. English frequency data is
derived from FrequencyWords/OpenSubtitles 2016 under CC BY-SA 4.0; Russian
frequency data is derived from `hingston/russian` / University of Leeds Corpus
under CC BY 2.5 and extended with project-generated word forms. The original
converter inputs named in JSON metadata (`en_words_raw.txt`/`ru_words_raw.txt`,
`convert_dictionaries.py`) are not shipped. See [NOTICE](../NOTICE),
`docs/architecture.md` and `docs/known-limitations.md` for attribution, source
URLs and modifications.
