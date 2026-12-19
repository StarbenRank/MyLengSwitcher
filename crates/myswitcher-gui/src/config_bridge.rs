//! Pure config-bridge helpers shared by the redesigned GUI and its screens:
//! draft validation and restart-required detection for fields that a running
//! daemon cannot apply via `ReloadConfig`.

use anyhow::Result;
use myswitcher_config::AppConfig;

/// Backend config fields whose change cannot be applied by a running daemon's
/// `ReloadConfig` and therefore requires a daemon restart.
///
/// `backend.mode`, `backend.socket_path` and `backend.capture_mode` are
/// explicitly rejected by the daemon's `prepare_reload`. The remaining
/// `backend.*` fields are read once at daemon startup when the capture/layout
/// backend is constructed (`enable_evdev`, `enable_x11`, `enable_wayland`,
/// `wayland_method`, `kde_dbus_service`, `monitored_devices`,
/// `excluded_window_classes`), so a reload cannot make them take effect either.
/// `engine.timings` is intentionally NOT listed: the replacement path re-reads
/// it from the live config for every operation, so it is reload-safe.
/// `debug.*` (the tracing subscriber is built once in the daemon's `main`) and
/// `dictionaries.*` (the lexicon is configured once at daemon startup) are
/// read at startup only, so changing them also needs a daemon restart even
/// though `ReloadConfig` accepts the config file.
///
/// Returned names are stable dotted config keys in declaration order.
pub(crate) fn restart_required_fields(old: &AppConfig, new: &AppConfig) -> Vec<&'static str> {
    let old_backend = &old.backend;
    let new_backend = &new.backend;
    let mut fields = Vec::new();
    if old_backend.mode != new_backend.mode {
        fields.push("backend.mode");
    }
    if old_backend.socket_path != new_backend.socket_path {
        fields.push("backend.socket_path");
    }
    if old_backend.capture_mode != new_backend.capture_mode {
        fields.push("backend.capture_mode");
    }
    if old_backend.enable_evdev != new_backend.enable_evdev {
        fields.push("backend.enable_evdev");
    }
    if old_backend.enable_x11 != new_backend.enable_x11 {
        fields.push("backend.enable_x11");
    }
    if old_backend.enable_wayland != new_backend.enable_wayland {
        fields.push("backend.enable_wayland");
    }
    if old_backend.wayland_method != new_backend.wayland_method {
        fields.push("backend.wayland_method");
    }
    if old_backend.kde_dbus_service != new_backend.kde_dbus_service {
        fields.push("backend.kde_dbus_service");
    }
    if old_backend.monitored_devices != new_backend.monitored_devices {
        fields.push("backend.monitored_devices");
    }
    if old_backend.excluded_window_classes != new_backend.excluded_window_classes {
        fields.push("backend.excluded_window_classes");
    }
    if old.dictionaries.enable_external_dicts != new.dictionaries.enable_external_dicts {
        fields.push("dictionaries.enable_external_dicts");
    }
    if old.dictionaries.max_dict_words != new.dictionaries.max_dict_words {
        fields.push("dictionaries.max_dict_words");
    }
    if old.dictionaries.dict_path != new.dictionaries.dict_path {
        fields.push("dictionaries.dict_path");
    }
    if old.debug.level != new.debug.level {
        fields.push("debug.level");
    }
    if old.debug.log_to_file != new.debug.log_to_file {
        fields.push("debug.log_to_file");
    }
    fields
}

/// Validates a GUI config draft before it is saved/reloaded.
///
/// Wraps [`AppConfig::validate`] and adds the GUI-only constraints for fields
/// edited directly by the screens. Window dimensions live in GUI-only state
/// (`gui_state.toml`) and are sanitized in `app::initial_window_size`, so they
/// are deliberately not part of `AppConfig` validation here.
pub(crate) fn validate_draft(config: &AppConfig) -> Result<()> {
    config.validate()?;
    anyhow::ensure!(
        config.features.singleshift_window_ms > 0,
        "features.singleshift_window_ms must be > 0"
    );
    Ok(())
}

/// Formats the restart-required notice for a list of changed field names.
/// Returns an empty string when no restart is required.
pub(crate) fn build_restart_notes<F: AsRef<str>>(fields: &[F]) -> String {
    if fields.is_empty() {
        return String::new();
    }
    let joined = fields
        .iter()
        .map(|field| field.as_ref())
        .collect::<Vec<_>>()
        .join(", ");
    format!("Daemon restart required to apply: {joined}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use myswitcher_config::{BackendMode, CaptureMode};
    use std::path::PathBuf;

    #[test]
    fn unchanged_config_requires_no_restart() {
        let config = AppConfig::default();
        assert!(restart_required_fields(&config, &config).is_empty());
        assert!(build_restart_notes::<&str>(&[]).is_empty());
    }

    #[test]
    fn each_backend_field_change_requests_restart() {
        let before = AppConfig::default();
        let cases: Vec<(&'static str, AppConfig)> = {
            let mut cases = Vec::new();

            let mut cfg = before.clone();
            cfg.backend.mode = BackendMode::Wayland;
            cases.push(("backend.mode", cfg));

            let mut cfg = before.clone();
            cfg.backend.socket_path = Some(PathBuf::from("/tmp/custom-myswitcher.sock"));
            cases.push(("backend.socket_path", cfg));

            let mut cfg = before.clone();
            cfg.backend.capture_mode = CaptureMode::Grab;
            cases.push(("backend.capture_mode", cfg));

            let mut cfg = before.clone();
            cfg.backend.enable_evdev = !before.backend.enable_evdev;
            cases.push(("backend.enable_evdev", cfg));

            let mut cfg = before.clone();
            cfg.backend.enable_x11 = !before.backend.enable_x11;
            cases.push(("backend.enable_x11", cfg));

            let mut cfg = before.clone();
            cfg.backend.enable_wayland = !before.backend.enable_wayland;
            cases.push(("backend.enable_wayland", cfg));

            let mut cfg = before.clone();
            cfg.backend.wayland_method = "evdev".to_string();
            cases.push(("backend.wayland_method", cfg));

            let mut cfg = before.clone();
            cfg.backend.kde_dbus_service = "org.kde.other".to_string();
            cases.push(("backend.kde_dbus_service", cfg));

            let mut cfg = before.clone();
            cfg.backend.monitored_devices = vec!["/dev/input/event7".to_string()];
            cases.push(("backend.monitored_devices", cfg));

            let mut cfg = before.clone();
            cfg.backend
                .excluded_window_classes
                .push("custom_terminal".to_string());
            cases.push(("backend.excluded_window_classes", cfg));

            cases
        };

        for (field, after) in cases {
            let changed = restart_required_fields(&before, &after);
            assert_eq!(
                changed,
                vec![field],
                "changing {field} must report exactly that restart field"
            );
        }
    }

    #[test]
    fn multiple_backend_changes_keep_stable_field_names() {
        let before = AppConfig::default();
        let mut after = before.clone();
        after.backend.mode = BackendMode::Wayland;
        after.backend.capture_mode = CaptureMode::Grab;
        after.backend.socket_path = Some(PathBuf::from("/tmp/custom.sock"));
        assert_eq!(
            restart_required_fields(&before, &after),
            vec![
                "backend.mode",
                "backend.socket_path",
                "backend.capture_mode"
            ]
        );
    }

    #[test]
    fn non_backend_changes_require_no_restart() {
        let before = AppConfig::default();

        let mut general = before.clone();
        general.general.auto_switch = !before.general.auto_switch;
        general.general.enable_typo_fix = !before.general.enable_typo_fix;
        assert!(restart_required_fields(&before, &general).is_empty());

        let mut engine = before.clone();
        engine.engine.correction_threshold = Some(2.5);
        engine.engine.pair_dictionary.strict = !before.engine.pair_dictionary.strict;
        assert!(restart_required_fields(&before, &engine).is_empty());

        let mut timings = before.clone();
        timings.engine.timings.per_char_delay_ms =
            before.engine.timings.per_char_delay_ms.saturating_add(1);
        timings.app_profiles.push(myswitcher_config::AppProfile {
            r#match: "kitty".to_string(),
            injection_delay_ms: 20,
            layout_switch_delay_ms: 15,
        });
        assert!(
            restart_required_fields(&before, &timings).is_empty(),
            "engine.timings/app_profiles are re-read on each replacement"
        );

        let mut features = before.clone();
        features.features.singleshift = !before.features.singleshift;
        features.features.double_shift_enabled = !before.features.double_shift_enabled;
        assert!(restart_required_fields(&before, &features).is_empty());
    }

    #[test]
    fn startup_only_debug_and_dictionary_changes_require_restart() {
        let before = AppConfig::default();

        let mut debug_level = before.clone();
        debug_level.debug.level = "debug".to_string();
        assert_eq!(
            restart_required_fields(&before, &debug_level),
            vec!["debug.level"]
        );

        let mut debug_file = before.clone();
        debug_file.debug.log_to_file = !before.debug.log_to_file;
        assert_eq!(
            restart_required_fields(&before, &debug_file),
            vec!["debug.log_to_file"]
        );

        let mut dicts = before.clone();
        dicts.dictionaries.enable_external_dicts = !before.dictionaries.enable_external_dicts;
        dicts.dictionaries.max_dict_words = 1234;
        dicts.dictionaries.dict_path = "/tmp/custom-dicts".to_string();
        assert_eq!(
            restart_required_fields(&before, &dicts),
            vec![
                "dictionaries.enable_external_dicts",
                "dictionaries.max_dict_words",
                "dictionaries.dict_path",
            ]
        );
    }

    #[test]
    fn build_restart_notes_lists_fields_or_is_empty() {
        assert_eq!(
            build_restart_notes(&["backend.mode", "backend.capture_mode"]),
            "Daemon restart required to apply: backend.mode, backend.capture_mode"
        );
        let owned = vec!["backend.mode".to_string()];
        assert_eq!(
            build_restart_notes(&owned),
            "Daemon restart required to apply: backend.mode"
        );
        assert_eq!(build_restart_notes::<String>(&[]), "");
    }

    #[test]
    fn validate_draft_accepts_default_and_rejects_invalid_configs() {
        let valid = AppConfig::default();
        validate_draft(&valid).expect("default config must be valid");

        let mut zero_len = valid.clone();
        zero_len.general.min_auto_len = 0;
        let err = validate_draft(&zero_len).expect_err("min_auto_len=0 must be rejected");
        assert!(err.to_string().contains("general.min_auto_len"));
        assert!(validate_draft(&zero_len).is_err());

        let mut loud = valid.clone();
        loud.sounds.volume = 101;
        assert!(validate_draft(&loud)
            .expect_err("volume > 100 must be rejected")
            .to_string()
            .contains("sounds.volume"));

        let mut telemetry = valid.clone();
        telemetry.privacy.telemetry_enabled = true;
        assert!(validate_draft(&telemetry).is_err());

        let mut wayland = valid.clone();
        wayland.backend.wayland_method = "bogus-method".to_string();
        assert!(validate_draft(&wayland)
            .expect_err("unknown wayland method must be rejected")
            .to_string()
            .contains("backend.wayland_method"));

        let mut zero_window = valid.clone();
        zero_window.features.singleshift_window_ms = 0;
        assert!(validate_draft(&zero_window)
            .expect_err("zero singleshift window must be rejected")
            .to_string()
            .contains("singleshift_window_ms"));
    }
}
