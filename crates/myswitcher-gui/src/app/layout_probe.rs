//! Headless egui visual layout probe harness for `MySwitcherGui`.
//!
//! This test-only child module of `app` constructs a deterministic
//! `MySwitcherGui` without bootstrap side effects (temp paths, fake daemon
//! status, no tray/daemon/poller/single-instance), renders real screens and
//! the real app shell into an off-screen `egui::Context`, and inspects the
//! paint list for geometry issues.
//!
//! The harness reports visible geometry issues in [`ProbeOutput`]; the smoke
//! tests stay non-failing on known unrelated issues, while targeted
//! regressions (such as onboarding at 520 px) assert clean geometry.

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::poller::new_auto_switch_epoch;
use crate::theme::Palette;
use crate::viewmodel::ScreenPage;
use eframe::egui::{
    self,
    epaint::{ClippedShape, Shape, TextShape},
    Color32, Pos2, Rect,
};
use myswitcher_config::{AppConfig, AppPaths, UiLanguage};
use myswitcher_core::{Layout, UserRuleTarget};
use myswitcher_ipc::{DaemonStatus, StatsSnapshot};
use myswitcher_platform::{
    BackendCapabilities, ClipboardCapability, PlatformDiagnostics, SessionType, SupportLevel,
};

use super::{MessageType, MySwitcherGui, ShellPanels};

/// Tolerance in logical pixels for a shape to count as escaping the screen.
pub(crate) const OUT_OF_BOUNDS_TOLERANCE_PX: f32 = 0.5;
/// Minimum fill alpha for a later shape to count as an opaque text cover.
pub(crate) const OPAQUE_FILL_MIN_ALPHA: u8 = 250;
/// Text-overlay overlap ratio above which the text counts as covered.
pub(crate) const COVERED_TEXT_AREA_RATIO: f32 = 0.25;
/// Vertical overlap ratio that counts as a full glyph-height band.
pub(crate) const COVERED_TEXT_FULL_HEIGHT_RATIO: f32 = 0.90;
/// Minimum horizontal overlap width (logical px) for the full-height band rule.
pub(crate) const COVERED_TEXT_MIN_BAND_WIDTH_PX: f32 = 2.0;

static TEMP_ROOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for a hermetic probe application instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeAppOptions {
    /// Interface language used by `config.gui.language`.
    pub(crate) language: UiLanguage,
    /// Whether the first-run onboarding wizard is already done.
    pub(crate) onboarding_done: bool,
    /// Whether a fake daemon status/statistics snapshot is present.
    pub(crate) daemon_running: bool,
    /// Fake daemon `auto_switch` state (also mirrored into local config).
    pub(crate) auto_switch: bool,
}

/// Owns the temp root used by a probe app and removes it on drop.
pub(crate) struct ProbeEnv {
    root: PathBuf,
    /// The deterministic GUI state under test.
    pub(crate) app: MySwitcherGui,
}

impl ProbeEnv {
    /// Renders a single page against this environment.
    pub(crate) fn render(
        &mut self,
        page: ScreenPage,
        width: f32,
        height: f32,
        palette: Palette,
    ) -> ProbeOutput {
        render_probe(&mut self.app, page, width, height, palette)
    }
}

impl Drop for ProbeEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Issue for one visible shape whose clipped bounds escape the screen rect.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutOfBoundsIssue {
    /// Shape variant name (`rect`, `circle`, `text`, ...).
    pub(crate) kind: &'static str,
    /// Visible shape bounding box after intersecting its clip rect.
    pub(crate) bbox: Rect,
    /// The shape's clip rect from the clipped paint list.
    pub(crate) clip_rect: Rect,
    /// Largest distance outside the screen rect, in logical pixels.
    pub(crate) overflow_px: f32,
    /// Text preview for text shapes (for debugging).
    pub(crate) text: Option<String>,
}

/// Issue for a text shape drawn earlier and later covered by an opaque fill.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CoveredTextIssue {
    /// Collapsed text preview from the covered text shape.
    pub(crate) text: String,
    /// Visible text bounding box after intersecting its clip rect.
    pub(crate) text_rect: Rect,
    /// Visible covering shape bounding box after intersecting its clip rect.
    pub(crate) overlay_rect: Rect,
    /// Fraction of the text bbox area overlapped by the covering shape.
    pub(crate) overlap_ratio: f32,
    /// Fraction of the text bbox height overlapped by the covering shape.
    pub(crate) vertical_cover: f32,
    /// Covering shape kind (`rect` or `circle`).
    pub(crate) overlay_kind: &'static str,
}

/// Result of one headless screen probe.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProbeOutput {
    pub(crate) page: ScreenPage,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) palette: Palette,
    /// Number of raw `ClippedShape` entries returned by the final frame.
    pub(crate) clipped_shape_count: usize,
    pub(crate) out_of_bounds: Vec<OutOfBoundsIssue>,
    pub(crate) covered_text: Vec<CoveredTextIssue>,
    /// Outer panel rects from the second (stabilized) frame.
    pub(crate) panels: ShellPanels,
}

/// Constructs a deterministic `MySwitcherGui` without bootstrap side effects.
///
/// All paths live under a unique temp root removed by [`ProbeEnv`] on drop.
/// No tray, GTK, daemon process, poller, single-instance lock, command or
/// socket request is created.
pub(crate) fn probe_app(options: ProbeAppOptions) -> ProbeEnv {
    let root = unique_probe_root();
    fs::create_dir_all(&root).expect("create layout probe temp root");
    let paths = hermetic_app_paths(&root);
    paths.ensure().expect("create hermetic app directories");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("create current-thread tokio runtime for layout probe");

    let mut config = AppConfig::default();
    config.gui.language = options.language;
    config.general.auto_switch = options.auto_switch;

    let platform = test_platform_diagnostics();
    let daemon_status = options.daemon_running.then(|| DaemonStatus {
        mode: "configured".to_string(),
        auto_switch: options.auto_switch,
        active_layout: Layout::EnUs,
        backend_name: "test".to_string(),
        last_error: None,
        portable_mode: false,
        platform: platform.clone(),
        capture_mode: "passive".to_string(),
    });
    let stats_snapshot = options.daemon_running.then(StatsSnapshot::default);

    let gui_state = crate::state::GuiState {
        onboarding_done: options.onboarding_done,
        ..Default::default()
    };

    let app = MySwitcherGui {
        runtime,
        paths: paths.clone(),
        config_path: paths.config_path.clone(),
        socket_path: paths.socket_path.clone(),
        config: config.clone(),
        config_snapshot: config.clone(),
        page: ScreenPage::Home,
        daemon_status,
        local_platform: platform,
        local_platform_refreshed: Some(std::time::Instant::now()),
        stats_snapshot,
        stats_poll_failed: false,
        message: String::new(),
        message_type: MessageType::Info,
        udev_status: super::UdevStatus::default(),
        service_status: super::ServiceStatus::default(),
        install_in_progress: super::InstallInProgress::new(),
        new_exception_app: String::new(),
        new_rule_word: String::new(),
        new_rule_target: UserRuleTarget::Ru,
        user_rules: None,
        app_profiles_draft: Vec::new(),
        _tray: None,
        tray_menu: None,
        daemon_process: None,
        confirm_remove_traces: false,
        poller: None,
        auto_switch_epoch: new_auto_switch_epoch(),
        system_dark: false,
        theme_probe: crate::theme::SystemThemeProbe::new(),
        gui_state,
        start_minimized: false,
        single_instance: None,
        restart_required: Vec::new(),
        daemon_running_config: config,
        trace_cleanup_done: false,
        show_window_pending: false,
        quit_requested: false,
        last_gui_state_save: None,
        gui_state_dirty: false,
    };

    ProbeEnv { root, app }
}

/// Renders one page through the real shell in a headless egui context and
/// reports geometry issues found in the stabilized (second) frame.
///
/// `app.page` is set to `page` for the render and restored afterwards, even
/// if rendering panics.
pub(crate) fn render_probe(
    app: &mut MySwitcherGui,
    page: ScreenPage,
    width: f32,
    height: f32,
    palette: Palette,
) -> ProbeOutput {
    render_probe_with_step(app, page, width, height, palette, None).0
}

/// Rendered text shape with its raw (pre-clip) bounding box.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RenderedText {
    pub(crate) text: String,
    pub(crate) rect: Rect,
}

/// Diagnostics for one onboarding wizard step render.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OnboardingStepProbe {
    pub(crate) output: ProbeOutput,
    /// Raw horizontal overflow of painted shapes, ignoring clip rects (the
    /// scroll area clips overflowing cards horizontally, so visible-bounds
    /// checks alone would hide layout overflow).
    pub(crate) horizontal_out_of_bounds: Vec<OutOfBoundsIssue>,
    /// Shapes whose raw horizontal bounds exceed their own horizontal clip
    /// rect (e.g. a card or text clipped by the central ScrollArea viewport).
    pub(crate) clipped_horizontal_out_of_bounds: Vec<OutOfBoundsIssue>,
    pub(crate) texts: Vec<RenderedText>,
}

/// Diagnostics for one arbitrary screen render including raw horizontal bounds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PageGeometryProbe {
    pub(crate) output: ProbeOutput,
    /// Raw horizontal overflow of painted shapes, ignoring clip rects.
    pub(crate) horizontal_out_of_bounds: Vec<OutOfBoundsIssue>,
    /// Shapes whose raw horizontal bounds exceed their own horizontal clip
    /// rect (scroll-viewport clipping that visible-bounds checks miss).
    pub(crate) clipped_horizontal_out_of_bounds: Vec<OutOfBoundsIssue>,
    pub(crate) texts: Vec<RenderedText>,
}

/// Renders a single page and reports both clipped issues and raw bounds.
pub(crate) fn render_page_geometry_probe(
    app: &mut MySwitcherGui,
    page: ScreenPage,
    width: f32,
    height: f32,
    palette: Palette,
) -> PageGeometryProbe {
    let (output, shapes) = render_probe_with_step(app, page, width, height, palette, None);
    PageGeometryProbe {
        horizontal_out_of_bounds: unclipped_horizontal_issues(
            &shapes,
            width,
            OUT_OF_BOUNDS_TOLERANCE_PX,
        ),
        clipped_horizontal_out_of_bounds: clipped_horizontal_issues(
            &shapes,
            OUT_OF_BOUNDS_TOLERANCE_PX,
        ),
        texts: rendered_texts(&shapes),
        output,
    }
}

/// Renders the onboarding wizard at a specific step, seeding the wizard step
/// in the fresh probe context before the first frame.
pub(crate) fn render_onboarding_step_probe(
    app: &mut MySwitcherGui,
    step: usize,
    width: f32,
    height: f32,
    palette: Palette,
) -> OnboardingStepProbe {
    let (output, shapes) =
        render_probe_with_step(app, ScreenPage::Home, width, height, palette, Some(step));
    let horizontal_out_of_bounds =
        unclipped_horizontal_issues(&shapes, width, OUT_OF_BOUNDS_TOLERANCE_PX);
    let clipped_horizontal_out_of_bounds =
        clipped_horizontal_issues(&shapes, OUT_OF_BOUNDS_TOLERANCE_PX);
    let texts = rendered_texts(&shapes);
    OnboardingStepProbe {
        output,
        horizontal_out_of_bounds,
        clipped_horizontal_out_of_bounds,
        texts,
    }
}

fn render_probe_with_step(
    app: &mut MySwitcherGui,
    page: ScreenPage,
    width: f32,
    height: f32,
    palette: Palette,
    onboarding_step: Option<usize>,
) -> (ProbeOutput, Vec<ClippedShape>) {
    let ctx = egui::Context::default();
    if let Some(step) = onboarding_step {
        ctx.data_mut(|data| {
            data.insert_temp(
                crate::screens::onboarding::step_memory_id(),
                step.min(crate::screens::onboarding::ONBOARDING_STEPS - 1),
            );
        });
    }
    let screen_rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height));
    let previous_page = app.page;
    app.page = page;

    let mut last_panels = None;
    let render_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for frame_index in 0..2u32 {
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(f64::from(frame_index) / 60.0),
                ..Default::default()
            };
            let mut panels = None;
            let full_output = ctx.run(raw_input, |ctx| {
                crate::theme::apply_theme(ctx, palette);
                panels = Some(app.render_shell(ctx, palette));
            });
            last_panels = panels;
            if frame_index == 1 {
                return full_output;
            }
        }
        unreachable!("layout probe runs two frames")
    }));

    app.page = previous_page;
    let full_output = match render_result {
        Ok(output) => output,
        Err(payload) => std::panic::resume_unwind(payload),
    };

    let out_of_bounds =
        out_of_bounds_issues(&full_output.shapes, screen_rect, OUT_OF_BOUNDS_TOLERANCE_PX);
    let covered_text = covered_text_issues(&full_output.shapes);

    let output = ProbeOutput {
        page,
        width,
        height,
        palette,
        clipped_shape_count: full_output.shapes.len(),
        out_of_bounds,
        covered_text,
        panels: last_panels.expect("second probe frame reports shell panels"),
    };
    (output, full_output.shapes)
}

/// Renders a `pages × sizes × palettes` matrix against one probe environment.
pub(crate) fn probe_pages(
    env: &mut ProbeEnv,
    pages: &[ScreenPage],
    sizes: &[(f32, f32)],
    palettes: &[Palette],
) -> Vec<ProbeOutput> {
    let mut outputs = Vec::with_capacity(pages.len() * sizes.len() * palettes.len());
    for &page in pages {
        for &(width, height) in sizes {
            for &palette in palettes {
                outputs.push(env.render(page, width, height, palette));
            }
        }
    }
    outputs
}

fn unique_probe_root() -> PathBuf {
    let counter = TEMP_ROOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "myswitcher-gui-layout-probe-{}-{}-{}",
        std::process::id(),
        counter,
        nanos
    ))
}

fn hermetic_app_paths(root: &std::path::Path) -> AppPaths {
    AppPaths {
        portable_mode: false,
        portable_root: None,
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        state_dir: root.join("state"),
        log_dir: root.join("logs"),
        socket_path: root.join("sockets/myswitcherd.sock"),
        config_path: root.join("config/config.toml"),
        learning_path: root.join("data/learning.json"),
        stats_path: root.join("state/stats.json"),
        ml_model_path: root.join("data/tiny_model.json"),
        ml_feedback_path: root.join("data/ml_feedback.json"),
        crash_state_path: root.join("state/crash_state.json"),
    }
}

/// Static minimal platform fixture (no host probing).
fn test_platform_diagnostics() -> PlatformDiagnostics {
    PlatformDiagnostics {
        preferred_mode: "evdev".to_string(),
        session_type: SessionType::Wayland,
        desktop_environment: Some("KDE".to_string()),
        compositor: Some("kde-plasma".to_string()),
        backend: BackendCapabilities {
            backend_name: "evdev".to_string(),
            support_level: SupportLevel::Full,
            layout_query: true,
            layout_switch: true,
            raw_input_capture: true,
            text_injection: true,
            active_window_info: true,
            clipboard_selection: false,
            requires_input_devices: true,
            notes: Vec::new(),
        },
        clipboard: ClipboardCapability {
            available: false,
            backend: None,
            selected_text_supported: false,
            details: "test fixture".to_string(),
            missing_tools: Vec::new(),
        },
        evdev_access: true,
        uinput_access: true,
    }
}

/// Leaf shape together with the clip rect inherited from its `ClippedShape`.
struct FlatClippedShape<'a> {
    clip_rect: Rect,
    shape: &'a Shape,
}

fn flatten_clipped_shapes<'a>(shapes: &'a [ClippedShape]) -> Vec<FlatClippedShape<'a>> {
    fn collect<'a>(shape: &'a Shape, clip_rect: Rect, out: &mut Vec<FlatClippedShape<'a>>) {
        match shape {
            Shape::Vec(children) => {
                for child in children {
                    collect(child, clip_rect, out);
                }
            }
            other => out.push(FlatClippedShape {
                clip_rect,
                shape: other,
            }),
        }
    }

    let mut flat = Vec::new();
    for clipped in shapes {
        collect(&clipped.shape, clipped.clip_rect, &mut flat);
    }
    flat
}

/// Human-readable shape variant name for diagnostics.
pub(crate) fn shape_kind(shape: &Shape) -> &'static str {
    match shape {
        Shape::Noop => "noop",
        Shape::Vec(_) => "vec",
        Shape::Circle(_) => "circle",
        Shape::Ellipse(_) => "ellipse",
        Shape::LineSegment { .. } => "line_segment",
        Shape::Path(_) => "path",
        Shape::Rect(_) => "rect",
        Shape::Text(_) => "text",
        Shape::Mesh(_) => "mesh",
        Shape::QuadraticBezier(_) => "quadratic_bezier",
        Shape::CubicBezier(_) => "cubic_bezier",
        Shape::Callback(_) => "callback",
    }
}

fn points_bounds<'a>(points: impl IntoIterator<Item = &'a Pos2>) -> Option<Rect> {
    let mut iter = points.into_iter();
    let first = *iter.next()?;
    let mut min = first;
    let mut max = first;
    for point in iter {
        min.x = min.x.min(point.x);
        min.y = min.y.min(point.y);
        max.x = max.x.max(point.x);
        max.y = max.y.max(point.y);
    }
    Some(Rect::from_min_max(min, max))
}

/// Conservative axis-aligned bounds of a paint shape.
///
/// Invisible shapes (`Noop`, zero-width/unfilled strokes, empty meshes) yield
/// `None`. Bézier and path bounds use their point hulls.
pub(crate) fn shape_bounds(shape: &Shape) -> Option<Rect> {
    match shape {
        Shape::Rect(rect_shape) => {
            let visible = rect_shape.fill.a() > 0
                || (rect_shape.stroke.width > 0.0 && rect_shape.stroke.color.a() > 0);
            visible.then_some(rect_shape.rect)
        }
        Shape::Circle(circle) => {
            let visible = circle.radius > 0.0
                && (circle.fill.a() > 0
                    || (circle.stroke.width > 0.0 && circle.stroke.color.a() > 0));
            visible.then(|| {
                Rect::from_center_size(
                    circle.center,
                    egui::vec2(circle.radius * 2.0, circle.radius * 2.0),
                )
            })
        }
        Shape::Ellipse(ellipse) => {
            let visible = ellipse.radius.x > 0.0
                && ellipse.radius.y > 0.0
                && (ellipse.fill.a() > 0
                    || (ellipse.stroke.width > 0.0 && ellipse.stroke.color.a() > 0));
            visible.then(|| Rect::from_center_size(ellipse.center, ellipse.radius * 2.0))
        }
        Shape::Text(text_shape) => Some(text_shape.visual_bounding_rect()),
        Shape::LineSegment { points, stroke } => {
            if stroke.width <= 0.0 || stroke.color.a() == 0 {
                return None;
            }
            points_bounds(points.iter())
        }
        Shape::Path(path) => {
            if path.fill.a() == 0 && path.stroke.width <= 0.0 {
                return None;
            }
            points_bounds(path.points.iter())
        }
        Shape::QuadraticBezier(curve) => {
            if curve.fill.a() == 0 && curve.stroke.width <= 0.0 {
                return None;
            }
            points_bounds(curve.points.iter())
        }
        Shape::CubicBezier(curve) => {
            if curve.fill.a() == 0 && curve.stroke.width <= 0.0 {
                return None;
            }
            points_bounds(curve.points.iter())
        }
        Shape::Mesh(mesh) => {
            if mesh.indices.is_empty() {
                return None;
            }
            points_bounds(mesh.vertices.iter().map(|vertex| &vertex.pos))
        }
        Shape::Vec(shapes) => shapes
            .iter()
            .filter_map(shape_bounds)
            .reduce(|acc, rect| acc.union(rect)),
        Shape::Noop | Shape::Callback(_) => None,
    }
}

fn rect_has_area(rect: Rect) -> bool {
    rect.width().is_finite()
        && rect.height().is_finite()
        && rect.min.x.is_finite()
        && rect.min.y.is_finite()
        && rect.max.x.is_finite()
        && rect.max.y.is_finite()
        && rect.width() > 0.0
        && rect.height() > 0.0
}

/// Shape bounds after intersecting with its clip rect; zero-area/clipped-away
/// shapes yield `None`.
pub(crate) fn visible_shape_bounds(shape: &Shape, clip_rect: Rect) -> Option<Rect> {
    if !rect_has_area(clip_rect) {
        return None;
    }
    let bounds = shape_bounds(shape)?;
    if !rect_has_area(bounds) {
        return None;
    }
    let clipped = bounds.intersect(clip_rect);
    rect_has_area(clipped).then_some(clipped)
}

/// Largest distance (logical px) by which `bbox` escapes `screen_rect`, or
/// `None` if it stays inside within `tolerance`.
pub(crate) fn rect_escapes_screen(bbox: Rect, screen_rect: Rect, tolerance: f32) -> Option<f32> {
    let tolerance = tolerance.max(0.0);
    let overflow_left = (screen_rect.min.x - bbox.min.x).max(0.0);
    let overflow_right = (bbox.max.x - screen_rect.max.x).max(0.0);
    let overflow_top = (screen_rect.min.y - bbox.min.y).max(0.0);
    let overflow_bottom = (bbox.max.y - screen_rect.max.y).max(0.0);
    let overflow = overflow_left
        .max(overflow_right)
        .max(overflow_top)
        .max(overflow_bottom);
    (overflow > tolerance).then_some(overflow)
}

/// Finds visible shapes whose clipped bbox escapes the screen rect.
pub(crate) fn out_of_bounds_issues(
    shapes: &[ClippedShape],
    screen_rect: Rect,
    tolerance: f32,
) -> Vec<OutOfBoundsIssue> {
    let mut issues = Vec::new();
    for flat in flatten_clipped_shapes(shapes) {
        let Some(bbox) = visible_shape_bounds(flat.shape, flat.clip_rect) else {
            continue;
        };
        let Some(overflow_px) = rect_escapes_screen(bbox, screen_rect, tolerance) else {
            continue;
        };
        issues.push(OutOfBoundsIssue {
            kind: shape_kind(flat.shape),
            bbox,
            clip_rect: flat.clip_rect,
            overflow_px,
            text: match flat.shape {
                Shape::Text(text_shape) => Some(text_preview(text_shape)),
                _ => None,
            },
        });
    }
    issues
}

/// Finds painted shapes whose raw bounds escape `[0, width]` horizontally,
/// ignoring clip rects. Vertical scrolling content is not checked here.
pub(crate) fn unclipped_horizontal_issues(
    shapes: &[ClippedShape],
    width: f32,
    tolerance: f32,
) -> Vec<OutOfBoundsIssue> {
    let tolerance = tolerance.max(0.0);
    let mut issues = Vec::new();
    for flat in flatten_clipped_shapes(shapes) {
        let Some(bbox) = shape_bounds(flat.shape) else {
            continue;
        };
        if !rect_has_area(bbox) {
            continue;
        }
        let overflow_left = (-bbox.min.x).max(0.0);
        let overflow_right = (bbox.max.x - width).max(0.0);
        let overflow_px = overflow_left.max(overflow_right);
        if overflow_px <= tolerance {
            continue;
        }
        issues.push(OutOfBoundsIssue {
            kind: shape_kind(flat.shape),
            bbox,
            clip_rect: flat.clip_rect,
            overflow_px,
            text: match flat.shape {
                Shape::Text(text_shape) => Some(text_preview(text_shape)),
                _ => None,
            },
        });
    }
    issues
}

/// Finds shapes whose raw horizontal bounds exceed their own horizontal clip
/// rect (i.e. content the scroll viewport clips horizontally). This catches
/// cards/labels wider than the central content column even when they still
/// fit inside the outer window width.
pub(crate) fn clipped_horizontal_issues(
    shapes: &[ClippedShape],
    tolerance: f32,
) -> Vec<OutOfBoundsIssue> {
    let tolerance = tolerance.max(0.0);
    let mut issues = Vec::new();
    for flat in flatten_clipped_shapes(shapes) {
        let Some(bbox) = shape_bounds(flat.shape) else {
            continue;
        };
        if !rect_has_area(bbox) || !rect_has_area(flat.clip_rect) {
            continue;
        }
        // A panel background rect spans the full clip height and can pick up
        // a few extra pixels from a widget's layout min_rect without painting
        // any visible content outside the viewport; leave it to the clipped
        // visible-bounds check instead of treating it as a card overflow.
        let full_height_background = matches!(flat.shape, Shape::Rect(_))
            && bbox.min.y <= flat.clip_rect.min.y + 1.0
            && bbox.max.y >= flat.clip_rect.max.y - 1.0
            && bbox.height() >= flat.clip_rect.height() * 0.98;
        if full_height_background {
            continue;
        }
        let overflow_left = (flat.clip_rect.min.x - bbox.min.x).max(0.0);
        let overflow_right = (bbox.max.x - flat.clip_rect.max.x).max(0.0);
        let overflow_px = overflow_left.max(overflow_right);
        if overflow_px <= tolerance {
            continue;
        }
        issues.push(OutOfBoundsIssue {
            kind: shape_kind(flat.shape),
            bbox,
            clip_rect: flat.clip_rect,
            overflow_px,
            text: match flat.shape {
                Shape::Text(text_shape) => Some(text_preview(text_shape)),
                _ => None,
            },
        });
    }
    issues
}

/// Collects raw (pre-clip) bounds for every painted text shape.
pub(crate) fn rendered_texts(shapes: &[ClippedShape]) -> Vec<RenderedText> {
    let mut texts = Vec::new();
    for flat in flatten_clipped_shapes(shapes) {
        let Shape::Text(text_shape) = flat.shape else {
            continue;
        };
        let Some(rect) = shape_bounds(flat.shape) else {
            continue;
        };
        texts.push(RenderedText {
            text: text_shape.galley.text().to_owned(),
            rect,
        });
    }
    texts
}

fn text_preview(text_shape: &TextShape) -> String {
    let collapsed = text_shape
        .galley
        .text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    const MAX_PREVIEW_CHARS: usize = 80;
    let mut chars = collapsed.chars();
    let preview: String = chars.by_ref().take(MAX_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn is_opaque_fill(color: Color32) -> bool {
    color.a() >= OPAQUE_FILL_MIN_ALPHA
}

struct PendingText {
    preview: String,
    rect: Rect,
    flagged: bool,
}

struct OverlapMetrics {
    overlap_ratio: f32,
    vertical_cover: f32,
    horizontal_overlap: f32,
}

fn overlap_metrics(text_rect: Rect, overlay_rect: Rect) -> Option<OverlapMetrics> {
    let intersection = text_rect.intersect(overlay_rect);
    if !rect_has_area(intersection) {
        return None;
    }
    let text_area = text_rect.width() * text_rect.height();
    if text_area <= 0.0 {
        return None;
    }
    let overlap_area = intersection.width() * intersection.height();
    Some(OverlapMetrics {
        overlap_ratio: overlap_area / text_area,
        vertical_cover: intersection.height() / text_rect.height(),
        horizontal_overlap: intersection.width(),
    })
}

fn is_significant_cover(metrics: &OverlapMetrics) -> bool {
    metrics.overlap_ratio > COVERED_TEXT_AREA_RATIO
        || (metrics.vertical_cover >= COVERED_TEXT_FULL_HEIGHT_RATIO
            && metrics.horizontal_overlap >= COVERED_TEXT_MIN_BAND_WIDTH_PX)
}

fn report_overlays(
    pending: &mut [PendingText],
    issues: &mut Vec<CoveredTextIssue>,
    overlay_rect: Rect,
    overlay_kind: &'static str,
) {
    for entry in pending.iter_mut() {
        if entry.flagged {
            continue;
        }
        let Some(metrics) = overlap_metrics(entry.rect, overlay_rect) else {
            continue;
        };
        if !is_significant_cover(&metrics) {
            continue;
        }
        entry.flagged = true;
        issues.push(CoveredTextIssue {
            text: entry.preview.clone(),
            text_rect: entry.rect,
            overlay_rect,
            overlap_ratio: metrics.overlap_ratio,
            vertical_cover: metrics.vertical_cover,
            overlay_kind,
        });
    }
}

/// Finds text shapes drawn before a later opaque rectangle or circle that
/// significantly covers them in paint order.
pub(crate) fn covered_text_issues(shapes: &[ClippedShape]) -> Vec<CoveredTextIssue> {
    let mut pending: Vec<PendingText> = Vec::new();
    let mut issues = Vec::new();

    for flat in flatten_clipped_shapes(shapes) {
        match flat.shape {
            Shape::Text(text_shape) => {
                let Some(rect) = visible_shape_bounds(flat.shape, flat.clip_rect) else {
                    continue;
                };
                let preview = text_preview(text_shape);
                if preview.is_empty() {
                    continue;
                }
                pending.push(PendingText {
                    preview,
                    rect,
                    flagged: false,
                });
            }
            Shape::Rect(rect_shape) if is_opaque_fill(rect_shape.fill) => {
                let Some(overlay_rect) = visible_shape_bounds(flat.shape, flat.clip_rect) else {
                    continue;
                };
                report_overlays(&mut pending, &mut issues, overlay_rect, "rect");
            }
            Shape::Circle(circle) if is_opaque_fill(circle.fill) => {
                let Some(overlay_rect) = visible_shape_bounds(flat.shape, flat.clip_rect) else {
                    continue;
                };
                report_overlays(&mut pending, &mut issues, overlay_rect, "circle");
            }
            _ => {}
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{DARK, LIGHT};
    use eframe::egui::{pos2, vec2, Align2, CornerRadius, FontId};

    fn screen_rect() -> Rect {
        Rect::from_min_size(Pos2::ZERO, vec2(100.0, 100.0))
    }

    fn clipped(clip_rect: Rect, shape: Shape) -> ClippedShape {
        ClippedShape { clip_rect, shape }
    }

    fn filled_rect(rect: Rect, color: Color32) -> Shape {
        Shape::rect_filled(rect, CornerRadius::ZERO, color)
    }

    fn text_shape(text: &str, pos: Pos2, font_size: f32) -> Shape {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |_| {});
        ctx.fonts(|fonts| {
            Shape::text(
                fonts,
                pos,
                Align2::LEFT_TOP,
                text,
                FontId::proportional(font_size),
                Color32::WHITE,
            )
        })
    }

    #[test]
    fn geometry_helpers_tolerance_and_visibility() {
        let screen = screen_rect();
        let inside = Rect::from_min_size(pos2(10.0, 10.0), vec2(20.0, 20.0));
        assert_eq!(rect_escapes_screen(inside, screen, 0.5), None);

        // Exactly at tolerance is not an issue; just beyond is.
        let at_tolerance = Rect::from_min_size(pos2(90.0, 10.0), vec2(10.5, 20.0));
        assert_eq!(rect_escapes_screen(at_tolerance, screen, 0.5), None);
        let beyond = Rect::from_min_size(pos2(90.0, 10.0), vec2(10.6, 20.0));
        let overflow = rect_escapes_screen(beyond, screen, 0.5).expect("overflow expected");
        assert!((overflow - 0.6).abs() < 0.001);

        let shape = filled_rect(inside, Color32::WHITE);
        assert_eq!(visible_shape_bounds(&shape, screen), Some(inside));
        // Zero-area clip and zero-area shape are ignored.
        let empty_clip = Rect::from_min_size(Pos2::ZERO, vec2(0.0, 50.0));
        assert_eq!(visible_shape_bounds(&shape, empty_clip), None);
        let zero_area = filled_rect(
            Rect::from_min_size(pos2(10.0, 10.0), vec2(0.0, 20.0)),
            Color32::WHITE,
        );
        assert_eq!(visible_shape_bounds(&zero_area, screen), None);
        // Clipped-away shape yields None.
        let outside = filled_rect(
            Rect::from_min_size(pos2(200.0, 200.0), vec2(20.0, 20.0)),
            Color32::WHITE,
        );
        assert_eq!(visible_shape_bounds(&outside, screen), None);
    }

    #[test]
    fn out_of_bounds_flags_only_escaping_clipped_shapes() {
        let screen = screen_rect();
        let wide_clip = Rect::from_min_size(Pos2::ZERO, vec2(200.0, 200.0));
        let inside = clipped(
            wide_clip,
            filled_rect(
                Rect::from_min_size(pos2(10.0, 10.0), vec2(20.0, 20.0)),
                Color32::WHITE,
            ),
        );
        let escaping_rect = Rect::from_min_size(pos2(90.0, 10.0), vec2(20.0, 20.0));
        let outside = clipped(wide_clip, filled_rect(escaping_rect, Color32::WHITE));
        let clipped_away = clipped(
            screen,
            filled_rect(
                Rect::from_min_size(pos2(200.0, 200.0), vec2(20.0, 20.0)),
                Color32::WHITE,
            ),
        );
        let zero_area = clipped(
            wide_clip,
            filled_rect(
                Rect::from_min_size(pos2(10.0, 10.0), vec2(0.0, 20.0)),
                Color32::WHITE,
            ),
        );
        let invisible = clipped(wide_clip, filled_rect(escaping_rect, Color32::TRANSPARENT));

        let shapes = [inside, outside, clipped_away, zero_area, invisible];
        let issues = out_of_bounds_issues(&shapes, screen, OUT_OF_BOUNDS_TOLERANCE_PX);
        assert_eq!(issues.len(), 1, "issues: {issues:?}");
        let issue = &issues[0];
        assert_eq!(issue.kind, "rect");
        assert_eq!(issue.clip_rect, wide_clip);
        assert_eq!(issue.bbox, escaping_rect.intersect(wide_clip));
        assert!((issue.overflow_px - 10.0).abs() < 0.001);
        assert_eq!(issue.text, None);

        // Shape::Vec children are flattened with the parent clip rect.
        let nested = clipped(
            wide_clip,
            Shape::Vec(vec![filled_rect(escaping_rect, Color32::WHITE)]),
        );
        let nested_issues = out_of_bounds_issues(&[nested], screen, OUT_OF_BOUNDS_TOLERANCE_PX);
        assert_eq!(nested_issues.len(), 1);
        assert_eq!(nested_issues[0].kind, "rect");
    }

    #[test]
    fn covered_text_flags_later_opaque_overlay_only() {
        let clip = Rect::from_min_size(Pos2::ZERO, vec2(300.0, 200.0));
        let text = text_shape("Питание и раскладка", pos2(20.0, 20.0), 16.0);
        let text_bbox = shape_bounds(&text).expect("text bounds");
        assert!(text_bbox.width() > 20.0 && text_bbox.height() > 1.0);

        // Overlay covering half of the text width and full height -> >25% area.
        let cover_rect = Rect::from_min_size(
            text_bbox.min,
            vec2(text_bbox.width() * 0.5, text_bbox.height()),
        );
        let cover_shape = filled_rect(cover_rect, Color32::from_rgb(200, 0, 0));
        let text_clipped = clipped(clip, text.clone());
        let cover_clipped = clipped(clip, cover_shape.clone());

        let issues = covered_text_issues(&[text_clipped.clone(), cover_clipped.clone()]);
        assert_eq!(issues.len(), 1, "issues: {issues:?}");
        let issue = &issues[0];
        assert_eq!(issue.text, "Питание и раскладка");
        assert_eq!(issue.text_rect, text_bbox.intersect(clip));
        assert_eq!(issue.overlay_rect, cover_rect.intersect(clip));
        assert_eq!(issue.overlay_kind, "rect");
        assert!((issue.overlap_ratio - 0.5).abs() < 0.01);
        assert!((issue.vertical_cover - 1.0).abs() < 0.01);

        // Background painted before text is ignored.
        assert!(covered_text_issues(&[cover_clipped.clone(), text_clipped.clone()]).is_empty());

        // Transparent/semi-transparent overlay is not opaque.
        let transparent = clipped(clip, filled_rect(cover_rect, Color32::TRANSPARENT));
        let translucent = clipped(
            clip,
            filled_rect(
                cover_rect,
                Color32::from_rgba_unmultiplied(200, 0, 0, OPAQUE_FILL_MIN_ALPHA - 1),
            ),
        );
        assert!(covered_text_issues(&[text_clipped.clone(), transparent]).is_empty());
        assert!(covered_text_issues(&[text_clipped.clone(), translucent]).is_empty());

        // Small partial overlay (2% area, 20% height) is not significant.
        let small_rect = Rect::from_min_size(
            text_bbox.min,
            vec2(text_bbox.width() * 0.1, text_bbox.height() * 0.2),
        );
        let small = clipped(clip, filled_rect(small_rect, Color32::from_rgb(0, 0, 200)));
        assert!(covered_text_issues(&[text_clipped.clone(), small]).is_empty());

        // Full glyph-height band triggers even with a narrow width.
        let band_width = COVERED_TEXT_MIN_BAND_WIDTH_PX + 1.0;
        let band_rect = Rect::from_min_size(text_bbox.min, vec2(band_width, text_bbox.height()));
        let band = clipped(clip, filled_rect(band_rect, Color32::from_rgb(0, 0, 200)));
        let band_issues = covered_text_issues(&[text_clipped.clone(), band]);
        assert_eq!(band_issues.len(), 1, "issues: {band_issues:?}");
        assert!(band_issues[0].overlap_ratio < COVERED_TEXT_AREA_RATIO);
        assert!(band_issues[0].vertical_cover >= COVERED_TEXT_FULL_HEIGHT_RATIO);

        // Opaque circle drawn later also counts as cover.
        let circle_radius = text_bbox.width().max(text_bbox.height());
        let circle = clipped(
            clip,
            Shape::circle_filled(
                text_bbox.center(),
                circle_radius,
                Color32::from_rgb(0, 200, 0),
            ),
        );
        let circle_issues = covered_text_issues(&[text_clipped.clone(), circle]);
        assert_eq!(circle_issues.len(), 1, "issues: {circle_issues:?}");
        assert_eq!(circle_issues[0].overlay_kind, "circle");
        assert!((circle_issues[0].overlap_ratio - 1.0).abs() < 0.01);

        // Overlay entirely clipped away is ignored.
        let away_clip = Rect::from_min_size(pos2(350.0, 150.0), vec2(40.0, 40.0));
        let clipped_away = clipped(away_clip, cover_shape);
        assert!(covered_text_issues(&[text_clipped, clipped_away]).is_empty());
    }

    #[test]
    fn home_860x700_dark_russian_renders_non_empty_shapes() {
        let mut env = probe_app(ProbeAppOptions {
            language: UiLanguage::Russian,
            onboarding_done: true,
            daemon_running: true,
            auto_switch: true,
        });
        env.app.page = ScreenPage::About;
        let output = render_probe(&mut env.app, ScreenPage::Home, 860.0, 700.0, DARK);
        assert_eq!(output.page, ScreenPage::Home);
        assert_eq!(output.width, 860.0);
        assert_eq!(output.height, 700.0);
        assert_eq!(output.palette, DARK);
        assert_eq!(
            env.app.page,
            ScreenPage::About,
            "probe must restore the previous app page"
        );
        assert!(
            output.clipped_shape_count > 0,
            "Home 860x700 DARK RU produced no shapes (out_of_bounds={}, covered_text={})",
            output.out_of_bounds.len(),
            output.covered_text.len()
        );
    }

    #[test]
    fn home_520x520_light_russian_matrix_smoke() {
        let mut env = probe_app(ProbeAppOptions {
            language: UiLanguage::Russian,
            onboarding_done: true,
            daemon_running: true,
            auto_switch: true,
        });
        let outputs = probe_pages(&mut env, &[ScreenPage::Home], &[(520.0, 520.0)], &[LIGHT]);
        assert_eq!(outputs.len(), 1);
        let output = &outputs[0];
        assert_eq!(output.page, ScreenPage::Home);
        assert_eq!(output.width, 520.0);
        assert_eq!(output.height, 520.0);
        assert_eq!(output.palette, LIGHT);
        assert_eq!(env.app.page, ScreenPage::Home);
        assert!(
            output.clipped_shape_count > 0,
            "Home 520x520 LIGHT RU produced no shapes (out_of_bounds={}, covered_text={})",
            output.out_of_bounds.len(),
            output.covered_text.len()
        );
    }

    #[test]
    fn status_bar_spans_full_width_and_sidebar_stops_above_it() {
        const EPS: f32 = 0.5;
        let cases = [(520.0_f32, 520.0_f32), (520.0, 700.0), (860.0, 700.0)];
        for (width, height) in cases {
            for palette in [DARK, LIGHT] {
                for language in [UiLanguage::Russian, UiLanguage::English] {
                    let mut env = probe_app(ProbeAppOptions {
                        language,
                        onboarding_done: true,
                        daemon_running: true,
                        auto_switch: true,
                    });
                    let output = env.render(ScreenPage::Home, width, height, palette);
                    let panels = output.panels;
                    let context = format!(
                        "{width}x{height} {language:?} palette={palette:?} panels={panels:?}"
                    );
                    assert!(
                        panels.status_bar.min.x.abs() <= EPS,
                        "status bar must start at the left window edge: {context}"
                    );
                    assert!(
                        (panels.status_bar.max.x - width).abs() <= EPS,
                        "status bar must reach the right window edge: {context}"
                    );
                    assert!(
                        (panels.status_bar.min.y - (height - 34.0)).abs() <= 1.0,
                        "status bar must occupy the bottom strip: {context}"
                    );
                    assert!(
                        (panels.status_bar.max.y - height).abs() <= EPS,
                        "status bar must end at the bottom window edge: {context}"
                    );
                    assert!(
                        panels.sidebar.max.y <= panels.status_bar.min.y + EPS,
                        "sidebar must stop above the status bar: {context}"
                    );
                    assert!(
                        panels.central.max.y <= panels.status_bar.min.y + EPS,
                        "central page must stop above the status bar: {context}"
                    );
                    assert!(
                        panels.sidebar.min.x.abs() <= EPS
                            && panels.central.min.x >= panels.sidebar.max.x - EPS,
                        "sidebar and central page must not overlap: {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn onboarding_520_each_step_russian_and_english_stays_within_window() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        for language in [UiLanguage::Russian, UiLanguage::English] {
            let labels = onboard_labels(language);
            let mut env = probe_app(ProbeAppOptions {
                language,
                onboarding_done: false,
                daemon_running: true,
                auto_switch: true,
            });
            for step in 0..crate::screens::onboarding::ONBOARDING_STEPS {
                for (width, height) in
                    [(520.0_f32, 700.0_f32), (520.0, 520.0), (860.0, 700.0)]
                {
                    for palette in [LIGHT, DARK] {
                        let probe =
                            render_onboarding_step_probe(&mut env.app, step, width, height, palette);
                        let output = &probe.output;
                        let context = format!(
                            "onboarding step {step} {width}x{height} {language:?} \
                             palette={palette:?}"
                    );
                    assert!(output.clipped_shape_count > 0, "expected shapes: {context}");
                    assert!(
                        output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        output.out_of_bounds
                    );
                    let wide_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|text| text.rect.min.x < -EPS || text.rect.max.x > width + EPS)
                        .collect();
                    assert!(
                        probe.horizontal_out_of_bounds.is_empty(),
                        "unclipped shapes/cards exceed 0..{width}: {context}: {:?}; text={wide_texts:?}",
                        probe.horizontal_out_of_bounds
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    assert!(
                        output.covered_text.is_empty(),
                        "text is covered: {context}: {:?}",
                        output.covered_text
                    );

                    // Every expected navigation button must be painted and
                    // lie inside the window horizontally.
                    let last_step = step == crate::screens::onboarding::ONBOARDING_STEPS - 1;
                    let mut expected_labels = vec![
                        if last_step {
                            labels.finish
                        } else {
                            labels.next
                        },
                        labels.skip,
                    ];
                    if step > 0 {
                        expected_labels.push(labels.back);
                    }
                    for label in expected_labels {
                        let matches: Vec<_> = probe
                            .texts
                            .iter()
                            .filter(|rendered| rendered.text == label)
                            .collect();
                        assert!(
                            !matches.is_empty(),
                            "missing button label {label:?}: {context}"
                        );
                        for rendered in matches {
                            assert!(
                                rendered.rect.min.x >= -EPS && rendered.rect.max.x <= width + EPS,
                                "button {label:?} escapes 0..{width}: {context}: {:?}",
                                rendered.rect
                            );
                        }
                    }
                    }
                }
            }
        }
    }

    #[test]
    fn diagnostics_520_long_paths_wrap_within_window() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        for language in [UiLanguage::Russian, UiLanguage::English] {
            for palette in [DARK, LIGHT] {
                let mut env = probe_app(ProbeAppOptions {
                    language,
                    onboarding_done: true,
                    daemon_running: true,
                    auto_switch: true,
                });
                for (width, height) in [
                    (520.0_f32, 700.0_f32),
                    (520.0, 1000.0),
                    (520.0, 3200.0),
                    (860.0, 700.0),
                ] {
                    let probe = render_page_geometry_probe(
                        &mut env.app,
                        ScreenPage::Diagnostics,
                        width,
                        height,
                        palette,
                    );
                    let context =
                        format!("diagnostics {width}x{height} {language:?} palette={palette:?}");
                    assert!(
                        probe.output.clipped_shape_count > 0,
                        "expected shapes: {context}"
                    );
                    assert!(
                        probe.output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        probe.output.out_of_bounds
                    );
                    let wide_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|text| text.rect.min.x < -EPS || text.rect.max.x > width + EPS)
                        .collect();
                    let overflowing_texts: Vec<_> = probe
                        .horizontal_out_of_bounds
                        .iter()
                        .filter(|issue| issue.text.is_some())
                        .collect();
                    assert!(
                        wide_texts.is_empty() && overflowing_texts.is_empty(),
                        "text exceeds 0..{width}: {context}: wide={wide_texts:?} \
                         unclipped={overflowing_texts:?}"
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    let path_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|text| {
                            text.text.ends_with("/myswitcherd.sock")
                                || text.text.ends_with("/config.toml")
                        })
                        .collect();
                    let min_path_labels = if height > 800.0 || width > 700.0 { 2 } else { 1 };
                    assert!(
                        path_texts.len() >= min_path_labels,
                        "expected socket/config path labels ({min_path_labels}+): {context}: {:?}",
                        probe.texts.iter().map(|text| &text.text).collect::<Vec<_>>()
                    );
                    for path in path_texts {
                        assert!(
                            path.rect.min.x >= -EPS && path.rect.max.x <= width + EPS,
                            "path label escapes 0..{width}: {context}: {:?}",
                            path
                        );
                    }
                    if height >= 3000.0 {
                        let account_label = match language {
                            UiLanguage::Russian => {
                                "Учётная запись в группе myswitcher"
                            }
                            UiLanguage::English => {
                                "User account in myswitcher group"
                            }
                        };
                        let account_rows: Vec<_> = probe
                            .texts
                            .iter()
                            .filter(|text| text.text == account_label)
                            .collect();
                        assert!(
                            !account_rows.is_empty(),
                            "expected full-access status row {account_label:?} in tall diagnostics view: {context}"
                        );
                        for row in account_rows {
                            assert!(
                                row.rect.min.x >= -EPS
                                    && row.rect.max.x <= width + EPS,
                                "full-access row {account_label:?} escapes 0..{width}: \
                                 {context}: {:?}",
                                row.rect
                            );
                        }
                    }
                }
            }
        }
    }

    /// VIS-POWER-ROW: в узкой колонке 520px кнопки питания не должны
    /// накладываться на метку «Power»/«Питание» и не должны выходить за окно;
    /// на 860px строка остаётся плоской (метка слева, кнопки справа).
    #[test]
    fn home_power_row_buttons_do_not_overlap_power_label() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        for language in [UiLanguage::Russian, UiLanguage::English] {
            let (power, power_off, restart) = match language {
                UiLanguage::English => ("Power", "Power off", "Restart daemon"),
                UiLanguage::Russian => (
                    "Питание",
                    "Выключить питание",
                    "Перезапустить демон",
                ),
            };
            for palette in [DARK, LIGHT] {
                let mut env = probe_app(ProbeAppOptions {
                    language,
                    onboarding_done: true,
                    daemon_running: true,
                    auto_switch: true,
                });
                for (width, height) in
                    [(520.0_f32, 700.0_f32), (520.0, 520.0), (860.0, 700.0)]
                {
                    let probe = render_page_geometry_probe(
                        &mut env.app,
                        ScreenPage::Home,
                        width,
                        height,
                        palette,
                    );
                    let context =
                        format!("home power row {width}x{height} {language:?} palette={palette:?}");
                    assert!(
                        probe.output.clipped_shape_count > 0,
                        "expected shapes: {context}"
                    );
                    assert!(
                        probe.output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        probe.output.out_of_bounds
                    );
                    assert!(
                        probe.horizontal_out_of_bounds.is_empty(),
                        "unclipped shapes/cards exceed 0..{width}: {context}: {:?}",
                        probe.horizontal_out_of_bounds
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    assert!(
                        probe.output.covered_text.is_empty(),
                        "text is covered: {context}: {:?}",
                        probe.output.covered_text
                    );

                    let power_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|rendered| rendered.text == power)
                        .collect();
                    assert!(
                        !power_texts.is_empty(),
                        "missing Power label: {context}"
                    );
                    for label in [power_off, restart] {
                        let buttons: Vec<_> = probe
                            .texts
                            .iter()
                            .filter(|rendered| rendered.text == label)
                            .collect();
                        assert!(
                            !buttons.is_empty(),
                            "missing power-row button {label:?}: {context}"
                        );
                        for rendered in &buttons {
                            assert!(
                                rendered.rect.min.x >= -EPS
                                    && rendered.rect.max.x <= width + EPS,
                                "button {label:?} escapes 0..{width}: {context}: {:?}",
                                rendered.rect
                            );
                            if width >= 860.0 {
                                let row_delta = (rendered.rect.center().y
                                    - power_texts[0].rect.center().y)
                                    .abs();
                                assert!(
                                    row_delta <= 8.0,
                                    "at 860px button {label:?} must stay inline with \
                                     the Power label: delta={row_delta} {context}: \
                                     label={:?} button={:?}",
                                    power_texts[0].rect,
                                    rendered.rect
                                );
                            }
                        }
                        // Ни одна кнопка не пересекает метку Power ни по
                        // горизонтали на одной строке, ни целиком.
                        for rendered in &power_texts {
                            for button in &buttons {
                                let intersection =
                                    rendered.rect.intersect(button.rect);
                                assert!(
                                    !(intersection.width() > EPS
                                        && intersection.height() > EPS),
                                    "button {label:?} overlaps the Power label: \
                                     {context}: label={:?} button={:?}",
                                    rendered.rect,
                                    button.rect
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// карточка Interface с language/theme
    /// segmented-переключателями целиком помещается в 520px (RU и EN), все
    /// сегменты отрисованы внутри окна; 860px остаётся компактным.
    #[test]
    fn features_interface_rows_fit_520_and_860() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        for language in [UiLanguage::Russian, UiLanguage::English] {
            let theme_labels: [&str; 3] = match language {
                UiLanguage::English => ["System", "Dark", "Light"],
                UiLanguage::Russian => ["Системная", "Тёмная", "Светлая"],
            };
            for palette in [DARK, LIGHT] {
                let mut env = probe_app(ProbeAppOptions {
                    language,
                    onboarding_done: true,
                    daemon_running: true,
                    auto_switch: true,
                });
                for (width, height) in
                    [(520.0_f32, 700.0_f32), (520.0, 520.0), (860.0, 700.0)]
                {
                    let probe = render_page_geometry_probe(
                        &mut env.app,
                        ScreenPage::Features,
                        width,
                        height,
                        palette,
                    );
                    let context = format!(
                        "features interface rows {width}x{height} {language:?} \
                         palette={palette:?}"
                    );
                    assert!(
                        probe.output.clipped_shape_count > 0,
                        "expected shapes: {context}"
                    );
                    assert!(
                        probe.output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        probe.output.out_of_bounds
                    );
                    assert!(
                        probe.horizontal_out_of_bounds.is_empty(),
                        "unclipped shapes/cards exceed 0..{width}: {context}: {:?}",
                        probe.horizontal_out_of_bounds
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    assert!(
                        probe.output.covered_text.is_empty(),
                        "text is covered: {context}: {:?}",
                        probe.output.covered_text
                    );
                    for label in theme_labels {
                        let matches: Vec<_> = probe
                            .texts
                            .iter()
                            .filter(|rendered| rendered.text == label)
                            .collect();
                        assert!(
                            !matches.is_empty(),
                            "missing theme segment {label:?}: {context}"
                        );
                        for rendered in matches {
                            assert!(
                                rendered.rect.min.x >= -EPS
                                    && rendered.rect.max.x <= width + EPS,
                                "theme segment {label:?} escapes 0..{width}: \
                                 {context}: {:?}",
                                rendered.rect
                            );
                        }
                    }
                }
            }
        }
    }

    /// строки override'ов движка
    /// (checkbox/toggle/drag-value с «сырыми» именами полей) не расширяют
    /// карточки за пределы окна 520px и не обрезают контролы. Присутствие
    /// всех полей проверяется на высоком окне, где страница видна целиком.
    #[test]
    fn advanced_engine_override_rows_fit_520() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        const ENGINE_FIELD_LABELS: [&str; 9] = [
            "engine.confidence_margin",
            "engine.enable_typo_fix",
            "engine.enable_case_fix",
            "engine.enable_yofication",
            "engine.allow_manual_in_terminal",
            "engine.replace_on_enter",
            "engine.auto_requires_dict_output",
            "engine.auto_long_mapped_min_len",
            "engine.allow_short_pair_conversions",
        ];
        for language in [UiLanguage::Russian, UiLanguage::English] {
            for palette in [DARK, LIGHT] {
                let mut env = probe_app(ProbeAppOptions {
                    language,
                    onboarding_done: true,
                    daemon_running: true,
                    auto_switch: true,
                });
                for (width, height) in [
                    (520.0_f32, 700.0_f32),
                    (520.0, 520.0),
                    (860.0, 700.0),
                    (520.0, 2200.0),
                ] {
                    let probe = render_page_geometry_probe(
                        &mut env.app,
                        ScreenPage::Advanced,
                        width,
                        height,
                        palette,
                    );
                    let context = format!(
                        "advanced engine rows {width}x{height} {language:?} \
                         palette={palette:?}"
                    );
                    assert!(
                        probe.output.clipped_shape_count > 0,
                        "expected shapes: {context}"
                    );
                    assert!(
                        probe.output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        probe.output.out_of_bounds
                    );
                    assert!(
                        probe.horizontal_out_of_bounds.is_empty(),
                        "unclipped shapes/cards exceed 0..{width}: {context}: {:?}",
                        probe.horizontal_out_of_bounds
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    let wide_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|text| {
                            text.rect.min.x < -EPS || text.rect.max.x > width + EPS
                        })
                        .collect();
                    assert!(
                        wide_texts.is_empty(),
                        "text exceeds 0..{width}: {context}: {wide_texts:?}"
                    );
                    if height >= 2200.0 {
                        for label in ENGINE_FIELD_LABELS {
                            assert!(
                                probe.texts.iter().any(|text| text.text == label),
                                "missing engine field label {label:?} (page must be \
                                 fully visible at {height}px): {context}: {:?}",
                                probe
                                    .texts
                                    .iter()
                                    .map(|text| &text.text)
                                    .collect::<Vec<_>>()
                            );
                        }
                    }
                }
            }
        }
    }

    /// About hotkey legend wraps inside the content
    /// column at 520 and 860 widths in both languages/palettes.
    #[test]
    fn about_520_hotkey_rows_fit_within_window() {
        const EPS: f32 = OUT_OF_BOUNDS_TOLERANCE_PX;
        for language in [UiLanguage::Russian, UiLanguage::English] {
            let legend_labels: [&str; 4] = match language {
                UiLanguage::English => [
                    "Convert last word",
                    "Convert selection",
                    "Toggle auto-switch",
                    "Switch layout",
                ],
                UiLanguage::Russian => [
                    "Исправить последнее слово",
                    "Исправить выделение",
                    "Переключить автопереключение",
                    "Сменить раскладку",
                ],
            };
            for palette in [DARK, LIGHT] {
                let mut env = probe_app(ProbeAppOptions {
                    language,
                    onboarding_done: true,
                    daemon_running: true,
                    auto_switch: true,
                });
                for (width, height) in [
                    (520.0_f32, 700.0_f32),
                    (520.0, 520.0),
                    (520.0, 2200.0),
                    (860.0, 700.0),
                ] {
                    let probe = render_page_geometry_probe(
                        &mut env.app,
                        ScreenPage::About,
                        width,
                        height,
                        palette,
                    );
                    let context =
                        format!("about {width}x{height} {language:?} palette={palette:?}");
                    assert!(
                        probe.output.clipped_shape_count > 0,
                        "expected shapes: {context}"
                    );
                    assert!(
                        probe.output.out_of_bounds.is_empty(),
                        "visible shapes escape the window: {context}: {:?}",
                        probe.output.out_of_bounds
                    );
                    assert!(
                        probe.horizontal_out_of_bounds.is_empty(),
                        "unclipped shapes/cards exceed 0..{width}: {context}: {:?}",
                        probe.horizontal_out_of_bounds
                    );
                    assert!(
                        probe.clipped_horizontal_out_of_bounds.is_empty(),
                        "scroll viewport clips shapes horizontally: {context}: {:?}",
                        probe.clipped_horizontal_out_of_bounds
                    );
                    assert!(
                        probe.output.covered_text.is_empty(),
                        "text is covered: {context}: {:?}",
                        probe.output.covered_text
                    );
                    let wide_texts: Vec<_> = probe
                        .texts
                        .iter()
                        .filter(|text| text.rect.min.x < -EPS || text.rect.max.x > width + EPS)
                        .collect();
                    assert!(
                        wide_texts.is_empty(),
                        "text exceeds 0..{width}: {context}: {wide_texts:?}"
                    );
                    // At the minimum 520x520 viewport the lower hotkey rows
                    // scroll below the fold; the tall viewport covers them all.
                    if height >= 700.0 {
                        for label in legend_labels {
                            assert!(
                                probe.texts.iter().any(|text| text.text == label),
                                "missing About hotkey label {label:?}: {context}"
                            );
                        }
                    }
                }
            }
        }
    }

    struct OnboardingLabels {
        back: &'static str,
        next: &'static str,
        finish: &'static str,
        skip: &'static str,
    }

    fn onboard_labels(language: UiLanguage) -> OnboardingLabels {
        match language {
            UiLanguage::English => OnboardingLabels {
                back: "Back",
                next: "Next",
                finish: "Finish",
                skip: "Skip setup",
            },
            UiLanguage::Russian => OnboardingLabels {
                back: "Назад",
                next: "Далее",
                finish: "Готово",
                skip: "Пропустить",
            },
        }
    }
}

