//! T5 integration-level fault and regression tests (hermetic).
//!
//! These exercise the public daemon library API for the grab watchdog (T5a)
//! and the mid-word revision planner/gate (T5b). No evdev/uinput/DBus/network
//! access: threads use short bounded timeouts and injected ungrab functions.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use myswitcher_config::FeaturesConfig;
use myswitcher_core::Layout;
use myswitcher_daemon::{midword, watchdog};

fn features(midword_enabled: bool, midword_shadow: bool) -> FeaturesConfig {
    FeaturesConfig {
        midword_enabled,
        midword_shadow,
        ..FeaturesConfig::default()
    }
}

// ---- T5a: heartbeat monitor -------------------------------------------------

#[test]
fn heartbeat_monitor_stall_boundary_matches_contract_timeout() {
    let t0 = Instant::now();
    let timeout = watchdog::GRAB_STALL_TIMEOUT;
    assert_eq!(timeout, Duration::from_millis(500));
    let mut monitor = watchdog::HeartbeatMonitor::new(10, t0);

    assert_eq!(
        monitor.poll(10, t0 + Duration::from_millis(499), timeout),
        watchdog::HeartbeatTick::Healthy
    );
    assert_eq!(
        monitor.poll(10, t0 + Duration::from_millis(500), timeout),
        watchdog::HeartbeatTick::Stalled
    );
}

#[test]
fn heartbeat_monitor_bump_resets_stall_clock_after_a_stall() {
    let t0 = Instant::now();
    let timeout = Duration::from_millis(500);
    let mut monitor = watchdog::HeartbeatMonitor::new(0, t0);

    // Would be stalled without a bump.
    assert_eq!(
        monitor.poll(0, t0 + Duration::from_millis(600), timeout),
        watchdog::HeartbeatTick::Stalled
    );
    // A bump at that moment re-arms the clock.
    assert_eq!(
        monitor.poll(1, t0 + Duration::from_millis(600), timeout),
        watchdog::HeartbeatTick::Healthy
    );
    assert_eq!(
        monitor.poll(1, t0 + Duration::from_millis(1099), timeout),
        watchdog::HeartbeatTick::Healthy
    );
    assert_eq!(
        monitor.poll(1, t0 + Duration::from_millis(1100), timeout),
        watchdog::HeartbeatTick::Stalled
    );
}

#[test]
fn heartbeat_monitor_zero_timeout_stalls_immediately_but_bump_is_healthy() {
    let t0 = Instant::now();
    let mut monitor = watchdog::HeartbeatMonitor::new(5, t0);
    assert_eq!(
        monitor.poll(5, t0, Duration::ZERO),
        watchdog::HeartbeatTick::Stalled
    );
    assert_eq!(
        monitor.poll(6, t0, Duration::ZERO),
        watchdog::HeartbeatTick::Healthy
    );
}

// ---- T5a: grab registry ----------------------------------------------------

#[test]
fn grab_registry_dedups_and_unregisters() {
    let calls = Arc::new(Mutex::new(Vec::<i32>::new()));
    let seen = Arc::clone(&calls);
    let registry = watchdog::GrabRegistry::with_ungrab_fn(Box::new(move |fd| {
        seen.lock().unwrap().push(fd);
        true
    }));
    registry.register_fd(7);
    registry.register_fd(7);
    registry.register_fd(8);
    registry.unregister_fd(7);
    registry.unregister_fd(7);

    assert_eq!(registry.force_ungrab_all(), 1);
    assert_eq!(*calls.lock().unwrap(), vec![8]);
}

#[test]
fn grab_registry_success_count_and_sticky_passive() {
    let registry = watchdog::GrabRegistry::with_ungrab_fn(Box::new(|fd| fd % 2 == 0));
    registry.register_fd(2);
    registry.register_fd(3);
    registry.register_fd(4);

    assert!(!registry.passive_requested());
    assert_eq!(registry.force_ungrab_all(), 2);
    registry.request_passive();
    assert!(registry.passive_requested());
    // Passive stays requested across further ungrab passes.
    assert_eq!(registry.force_ungrab_all(), 2);
    assert!(registry.passive_requested());
}

#[test]
fn grab_registry_snapshot_ignores_fds_registered_during_ungrab() {
    let slot: Arc<Mutex<Option<Arc<watchdog::GrabRegistry>>>> = Arc::new(Mutex::new(None));
    let slot_in_closure = Arc::clone(&slot);
    let registry = Arc::new(watchdog::GrabRegistry::with_ungrab_fn(Box::new(
        move |fd| {
            if fd == 100 {
                if let Some(reg) = slot_in_closure.lock().unwrap().as_ref() {
                    reg.register_fd(200);
                }
            }
            true
        },
    )));
    *slot.lock().unwrap() = Some(Arc::clone(&registry));
    registry.register_fd(100);

    // The fd registered during the callback is not part of this pass.
    assert_eq!(registry.force_ungrab_all(), 1);
    // It is picked up by the next pass.
    assert_eq!(registry.force_ungrab_all(), 2);
}

// ---- T5a: grab supervisor ---------------------------------------------------

#[test]
fn supervisor_triggers_once_on_stall_and_exits() {
    let heartbeat = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::<i32>::new()));
    let seen = Arc::clone(&calls);
    let registry = Arc::new(watchdog::GrabRegistry::with_ungrab_fn(Box::new(
        move |fd| {
            seen.lock().unwrap().push(fd);
            true
        },
    )));
    registry.register_fd(51);
    registry.register_fd(52);

    let handle = watchdog::spawn_grab_supervisor(
        Arc::clone(&heartbeat),
        stop,
        Arc::clone(&registry),
        Duration::from_millis(40),
        Duration::from_millis(5),
    )
    .expect("spawn supervisor");
    // The join is the assertion that the supervisor exits after one stall.
    handle.join().expect("supervisor must exit after a stall");

    assert!(registry.passive_requested());
    let mut recorded = calls.lock().unwrap().clone();
    recorded.sort_unstable();
    assert_eq!(recorded, vec![51, 52]);
}

#[test]
fn supervisor_does_not_trigger_while_heartbeat_advances() {
    let heartbeat = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let ungrabs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ungrabs);
    let registry = Arc::new(watchdog::GrabRegistry::with_ungrab_fn(Box::new(
        move |_fd| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        },
    )));
    registry.register_fd(61);

    let handle = watchdog::spawn_grab_supervisor(
        Arc::clone(&heartbeat),
        Arc::clone(&stop),
        Arc::clone(&registry),
        // Stall timeout well above the 20 ms bump cadence.
        Duration::from_millis(100),
        Duration::from_millis(5),
    )
    .expect("spawn supervisor");

    // Keep the heartbeat fresh for ~12x the stall timeout, then stop.
    for _ in 0..12 {
        watchdog::bump_heartbeat(&heartbeat);
        thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Release);
    handle.join().expect("supervisor must stop cleanly");

    assert!(!registry.passive_requested());
    assert_eq!(ungrabs.load(Ordering::SeqCst), 0);
}

#[test]
fn supervisor_exits_without_trigger_when_stop_already_set() {
    let heartbeat = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(true));
    let ungrabs = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ungrabs);
    let registry = Arc::new(watchdog::GrabRegistry::with_ungrab_fn(Box::new(
        move |_fd| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        },
    )));
    registry.register_fd(71);

    let handle = watchdog::spawn_grab_supervisor(
        heartbeat,
        stop,
        Arc::clone(&registry),
        Duration::from_millis(1),
        Duration::from_millis(1),
    )
    .expect("spawn supervisor");
    handle.join().expect("supervisor must exit");

    assert_eq!(ungrabs.load(Ordering::SeqCst), 0);
    assert!(!registry.passive_requested());
}

// ---- T5a: systemd watchdog period parsing ----------------------------------

#[test]
fn systemd_watchdog_period_parsing_edge_cases() {
    let ms = Duration::from_millis;
    assert_eq!(watchdog::systemd_watchdog_period(None), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("   ")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("0")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("-1")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("1.5")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("not-a-number")), None);
    // u64::MAX + 1 overflows the parse.
    assert_eq!(
        watchdog::systemd_watchdog_period(Some("18446744073709551616")),
        None
    );

    // Half of the systemd timeout, and timeouts too small to keep the ping
    // period above the heartbeat cadence are disabled instead of clamped.
    assert_eq!(watchdog::systemd_watchdog_period(Some("199999")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("200000")), None);
    assert_eq!(watchdog::systemd_watchdog_period(Some("200002")), None);
    assert_eq!(
        watchdog::systemd_watchdog_period(Some("400000")),
        Some(ms(200))
    );
    assert_eq!(
        watchdog::systemd_watchdog_period(Some(" 4000000\n")),
        Some(Duration::from_secs(2))
    );
    // Leading zeros and an explicit plus sign are accepted by integer parsing.
    assert_eq!(
        watchdog::systemd_watchdog_period(Some("+000200000")),
        None
    );
    assert_eq!(
        watchdog::systemd_watchdog_period(Some("+000400000")),
        Some(ms(200))
    );
}

// ---- T5b: midword feature truth table --------------------------------------

#[test]
fn midword_feature_truth_table_defaults_off_and_passive_disabled() {
    let default = FeaturesConfig::default();
    assert!(!default.midword_enabled);
    assert!(!default.midword_shadow);

    for (enabled, shadow) in [
        (false, false),
        (false, true),
        (true, false),
        (true, true),
    ] {
        let f = features(enabled, shadow);
        assert!(
            !midword::midword_active(true, &f),
            "passive capture must disable midword ({enabled},{shadow})"
        );
        assert_eq!(midword::midword_active(false, &f), enabled || shadow);
        assert_eq!(midword::midword_emit_enabled(&f), enabled && !shadow);
        assert_eq!(midword::midword_shadow_only(&f), shadow);
    }
}

#[test]
fn opposite_layout_pairs_only_en_and_ru() {
    assert_eq!(midword::opposite_layout(&Layout::EnUs), Some(Layout::Ru));
    assert_eq!(midword::opposite_layout(&Layout::Ru), Some(Layout::EnUs));
    assert_eq!(midword::opposite_layout(&Layout::Other("de".into())), None);
}

// ---- T5b: prefix gate matrix -----------------------------------------------

fn dict_has_prefix(layout: Layout, prefix: &str) -> bool {
    match layout {
        Layout::Ru => matches!(prefix, "пр" | "при" | "привет"),
        Layout::EnUs => matches!(prefix, "ghb" | "ghbdt"),
        Layout::Other(_) => false,
    }
}

#[test]
fn prefix_gate_dictionary_matrix() {
    // Target-only prefix flips.
    let candidate =
        midword::prefix_gate("gh", &Layout::EnUs, dict_has_prefix).expect("no source prefix for 'gh'");
    assert_eq!(candidate.source_token, "gh");
    assert_eq!(candidate.source_layout, Layout::EnUs);
    assert_eq!(candidate.mapped, "пр");
    assert_eq!(candidate.target_layout, Layout::Ru);

    // Both prefixes valid: do not flip early.
    assert!(midword::prefix_gate("ghb", &Layout::EnUs, dict_has_prefix).is_none());
    assert!(midword::prefix_gate("при", &Layout::Ru, dict_has_prefix).is_none());

    // Target missing: stay even though the source prefix exists.
    assert!(midword::prefix_gate("пр", &Layout::Ru, dict_has_prefix).is_none());
    assert!(midword::prefix_gate("zz", &Layout::EnUs, dict_has_prefix).is_none());

    // Longer token where only the target prefix exists.
    let longer =
        midword::prefix_gate("ghbdtn", &Layout::EnUs, dict_has_prefix).expect("target-only longer prefix");
    assert_eq!(longer.mapped, "привет");
    assert_eq!(longer.target_layout, Layout::Ru);

    // Unsupported layout, non-alphabetic token, too-short token.
    assert!(midword::prefix_gate("gh", &Layout::Other("de".into()), dict_has_prefix).is_none());
    assert!(midword::prefix_gate("gh1", &Layout::EnUs, dict_has_prefix).is_none());
    assert!(midword::prefix_gate("g", &Layout::EnUs, dict_has_prefix).is_none());
}

#[test]
fn prefix_gate_accepts_punctuation_keys_that_map_to_russian_letters() {
    let has_prefix = |layout: Layout, prefix: &str| {
        layout == Layout::Ru
            && matches!(prefix, "хл" | "хле" | "хлеб" | "люб" | "люблю" | "аж")
    };

    let bread = midword::prefix_gate("[kt,", &Layout::EnUs, has_prefix)
        .expect("'[kt,' (хлеб) contains punctuation keys mapped to Russian letters");
    assert_eq!(bread.source_token, "[kt,");
    assert_eq!(bread.source_layout, Layout::EnUs);
    assert_eq!(bread.mapped, "хлеб");
    assert_eq!(bread.target_layout, Layout::Ru);

    let love = midword::prefix_gate("k.,k.", &Layout::EnUs, has_prefix)
        .expect("'k.,k.' (люблю) contains punctuation keys mapped to Russian letters");
    assert_eq!(love.mapped, "люблю");

    let azh = midword::prefix_gate("f;", &Layout::EnUs, has_prefix)
        .expect("'f;' (аж) contains a punctuation key mapped to a Russian letter");
    assert_eq!(azh.mapped, "аж");
}

#[test]
fn prefix_gate_still_rejects_punctuation_only_and_non_letter_tokens() {
    let ru_prefix = |layout: Layout, _: &str| layout == Layout::Ru;
    // Punctuation keys may map to Russian letters, but a token made only of
    // them is not a word: ",," -> "бб", "..." -> "юю", ";;;" -> "жж".
    for token in [",,", "...", ";;;", "[", "'"] {
        assert!(
            midword::prefix_gate(token, &Layout::EnUs, ru_prefix).is_none(),
            "{token:?} is punctuation-only and must not be a midword candidate"
        );
    }
    // Digits and other non-letters keep rejecting the whole token.
    assert!(midword::prefix_gate("ab1", &Layout::EnUs, ru_prefix).is_none());
    assert!(midword::prefix_gate("a b", &Layout::EnUs, ru_prefix).is_none());
    // At least one real letter plus mapped punctuation stays accepted.
    assert!(midword::prefix_gate("f;", &Layout::EnUs, ru_prefix).is_some());
}

#[test]
fn prefix_gate_preserves_case_but_queries_lowercase() {
    let candidate =
        midword::prefix_gate("GH", &Layout::EnUs, dict_has_prefix).expect("uppercase target-only");
    assert_eq!(candidate.source_token, "GH");
    assert_eq!(candidate.mapped, "ПР");
    assert_eq!(candidate.target_layout, Layout::Ru);
}

// ---- T5b: generation guard ------------------------------------------------

#[test]
fn midword_guard_one_attempt_per_generation_then_next_press() {
    let mut guard = midword::MidwordGuard::new();
    assert!(guard.can_attempt());
    guard.mark_attempt();
    assert!(
        !guard.can_attempt(),
        "generation 0 attempt must block until the next press"
    );

    for expected in 1..=3u64 {
        assert_eq!(guard.on_physical_press(), expected);
        assert!(guard.can_attempt());
        guard.mark_attempt();
        assert!(!guard.can_attempt());
    }

    guard.reset();
    assert_eq!(guard.generation(), 0);
    assert!(guard.can_attempt());
}

// ---- T5b: shadow logging metadata ------------------------------------------

#[test]
fn shadow_trace_fields_are_metadata_only() {
    let candidate = midword::MidwordCandidate {
        source_token: "ghb".into(),
        source_layout: Layout::EnUs,
        mapped: "при".into(),
        target_layout: Layout::Ru,
    };
    let fields = midword::shadow_trace_fields("ghb", &candidate, 9);
    assert_eq!(fields, (3, 3, "en_US", "ru_RU", 9));
}
