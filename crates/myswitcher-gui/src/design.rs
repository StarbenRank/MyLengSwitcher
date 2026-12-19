//! Neutral Apple-2023 soft-touch design system for the redesigned GUI.
//!
//! All widgets are painter-driven and rely on the [`Palette`] from `theme`:
//! light background `#F5F5F7` with white cards, dark `#1C1C1E` with `#2C2C2E`
//! cards, calm blue accent `#007AFF`, 12-16 pt corner radii and subtle
//! 1 px borders. No emoji or icon fonts are used — vector icons are drawn
//! with the egui painter so they render on any headless/desktop setup.

use std::f32::consts::{PI, TAU};

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontId, Frame, InnerResponse, Margin, Pos2, Rect,
    Response, RichText, Sense, Shadow, Stroke, StrokeKind, Vec2, WidgetInfo, WidgetType,
};

use crate::theme::Palette;

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

/// Spacing scale: 6 pt.
pub(crate) const SPACING_XS: f32 = 6.0;
/// Spacing scale: 10 pt.
pub(crate) const SPACING_SM: f32 = 10.0;
/// Spacing scale: 16 pt.
pub(crate) const SPACING_MD: f32 = 16.0;
/// Spacing scale: 20 pt.
pub(crate) const SPACING_LG: f32 = 20.0;
/// Spacing scale: 28 pt.
pub(crate) const SPACING_XL: f32 = 28.0;

/// Control corner radius: 12 pt.
pub(crate) const RADIUS_CONTROL: u8 = 12;
/// Card corner radius: 16 pt.
pub(crate) const RADIUS_CARD: u8 = 16;

/// Width of the iOS-like toggle switch track.
const TOGGLE_WIDTH: f32 = 44.0;
/// Height of the iOS-like toggle switch track.
const TOGGLE_HEIGHT: f32 = 26.0;

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without a display)
// ---------------------------------------------------------------------------

/// Linearly interpolates two colors in gamma space while clamping `t`.
pub(crate) fn lerp_color(from: Color32, to: Color32, t: f32) -> Color32 {
    from.lerp_to_gamma(to, t.clamp(0.0, 1.0))
}

/// Builds points of a circular arc in screen coordinates (positive Y down).
fn arc_points(
    center: Pos2,
    radius: f32,
    start: f32,
    end: f32,
    segments: usize,
) -> Vec<Pos2> {
    let segments = segments.max(1);
    (0..=segments)
        .map(|index| {
            let t = index as f32 / segments as f32;
            let angle = start + (end - start) * t;
            egui::pos2(
                center.x + angle.cos() * radius,
                center.y + angle.sin() * radius,
            )
        })
        .collect()
}

/// Maps a pixel radius to a valid egui `CornerRadius`.
fn rounded(radius_px: f32) -> CornerRadius {
    CornerRadius::same(radius_px.round().clamp(1.0, 255.0) as u8)
}

// ---------------------------------------------------------------------------
// Cards, shadows, strokes
// ---------------------------------------------------------------------------

/// Soft, low-contrast drop shadow used behind cards.
pub(crate) fn card_shadow() -> Shadow {
    Shadow {
        offset: [0, 2],
        blur: 10,
        spread: 0,
        color: Color32::from_black_alpha(20),
    }
}

/// Subtle 1 px card border derived from the palette border with alpha.
pub(crate) fn card_stroke(palette: Palette) -> Stroke {
    Stroke::new(1.0_f32, palette.border.gamma_multiply(0.8))
}

/// Reusable soft-touch card frame (white/dark card, radius 16, soft shadow).
pub(crate) fn card_frame(palette: Palette) -> Frame {
    Frame::new()
        .fill(palette.card)
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .stroke(card_stroke(palette))
        .inner_margin(Margin::same(20))
        .shadow(card_shadow())
}

/// Soft rounded card with optional strong title. The card fills the available
/// width and returns the inner closure result together with the frame response.
pub(crate) fn card<R>(
    ui: &mut egui::Ui,
    palette: Palette,
    title: Option<&str>,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> InnerResponse<R> {
    card_frame(palette).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if let Some(title) = title {
            ui.add(egui::Label::new(
                RichText::new(title)
                    .size(16.0)
                    .strong()
                    .color(palette.ink),
            ));
            ui.add_space(SPACING_MD);
        }
        add_contents(ui)
    })
}

/// Section heading: strong 18 pt ink text.
#[allow(dead_code)] // tested design-system widget kept for reuse
pub(crate) fn section_heading(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
) -> Response {
    ui.add(egui::Label::new(
        RichText::new(text).size(18.0).strong().color(palette.ink),
    ))
}

/// Secondary explanatory hint text: muted 12 pt.
pub(crate) fn hint_text(ui: &mut egui::Ui, palette: Palette, text: &str) -> Response {
    ui.add(egui::Label::new(
        RichText::new(text).size(12.0).color(palette.muted),
    ))
}

// ---------------------------------------------------------------------------
// Toggles
// ---------------------------------------------------------------------------

/// Painter-drawn iOS-like toggle switch (44x26) with animated knob.
///
/// Clicking (or Space/Enter while focused) toggles `on` and marks the returned
/// response as changed. The track is the palette accent when on and a muted
/// translucent gray when off; the white knob slides over 150 ms.
pub(crate) fn toggle_switch(ui: &mut egui::Ui, palette: Palette, on: &mut bool) -> Response {
    let desired = Vec2::new(TOGGLE_WIDTH, TOGGLE_HEIGHT);
    let (rect, mut response) = ui.allocate_exact_size(desired, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let is_on = *on;
    let t = ui.ctx().animate_bool_with_time(response.id, is_on, 0.15);

    let off_track = palette.muted.gamma_multiply(0.38);
    let track_color = lerp_color(off_track, palette.blue, t);
    let painter = ui.painter();
    let track_radius = CornerRadius::same((TOGGLE_HEIGHT * 0.5).round() as u8);
    painter.rect_filled(rect, track_radius, track_color);
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(2.0),
            rounded(TOGGLE_HEIGHT * 0.5 + 2.0),
            Stroke::new(1.5_f32, palette.blue.gamma_multiply(0.7)),
            StrokeKind::Outside,
        );
    }

    let knob_radius = TOGGLE_HEIGHT * 0.5 - 2.0;
    let left_x = rect.left() + TOGGLE_HEIGHT * 0.5;
    let right_x = rect.right() - TOGGLE_HEIGHT * 0.5;
    let knob_x = egui::lerp(left_x..=right_x, t);
    let knob_center = egui::pos2(knob_x, rect.center().y);
    painter.circle_filled(
        knob_center + Vec2::new(0.0, 1.0),
        knob_radius + 0.5,
        Color32::from_black_alpha(28),
    );
    painter.circle_filled(knob_center, knob_radius, Color32::WHITE);

    let enabled = ui.is_enabled();
    response.widget_info(|| {
        WidgetInfo::selected(WidgetType::Checkbox, enabled, is_on, "Toggle")
    });
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Label row with a toggle switch on the right (no hint line).
/// Returns `true` when the value changed this frame.
#[allow(dead_code)] // tested design-system widget kept for reuse
pub(crate) fn toggle_row(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    on: &mut bool,
) -> bool {
    toggle_row_with_hint(ui, palette, label, "", on)
}

/// Label row with optional muted description under the label and a toggle
/// switch aligned to the right edge. Returns `true` when the value changed.
pub(crate) fn toggle_row_with_hint(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    hint: &str,
    on: &mut bool,
) -> bool {
    let row_width = ui.available_width();
    let gap = ui.spacing().item_spacing.x;
    let text_width = (row_width - TOGGLE_WIDTH - gap).max(40.0);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(text_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_width(text_width);
                ui.add(egui::Label::new(
                    RichText::new(label).size(14.0).color(palette.ink),
                ));
                if !hint.is_empty() {
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(
                        RichText::new(hint).size(12.0).color(palette.muted),
                    ));
                }
            },
        );
        ui.with_layout(
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                let response = toggle_switch(ui, palette, on);
                if response.changed() {
                    changed = true;
                }
            },
        );
    });
    changed
}

// ---------------------------------------------------------------------------
// Segmented control
// ---------------------------------------------------------------------------

/// Pill-shaped segmented control for small enum choices (theme, capture mode,
/// backend mode, language, …). The selected segment is filled with the blue
/// accent; clicking a different segment updates `current` and returns `true`.
pub(crate) fn segmented<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    palette: Palette,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    if options.is_empty() {
        return false;
    }
    let font = FontId::proportional(13.0);
    let inner_pad = 3.0_f32;
    let gap = 2.0_f32;
    let widths: Vec<f32> = options
        .iter()
        .map(|(_, label)| {
            let text_w = ui
                .painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), palette.ink)
                .size()
                .x;
            (text_w + 24.0_f32).max(56.0_f32)
        })
        .collect();
    let total_width = widths.iter().sum::<f32>()
        + gap * (options.len().saturating_sub(1) as f32)
        + inner_pad * 2.0;
    let height = 36.0_f32;
    // контрол не шире доступного места —
    // в узкой колонке 520px сумма сегментов была на пару пикселей шире
    // карточки и выталкивала её (и рамку панели) за край окна.
    let total_width = total_width.min(ui.available_width());
    let scale = if total_width < 1.0 {
        1.0
    } else {
        let raw_total = widths.iter().sum::<f32>()
            + gap * (options.len().saturating_sub(1) as f32)
            + inner_pad * 2.0;
        (total_width / raw_total).min(1.0)
    };
    let widths: Vec<f32> = widths
        .iter()
        .map(|width| (width * scale).max(24.0))
        .collect();
    let (rect, container_response) =
        ui.allocate_exact_size(Vec2::new(total_width, height), Sense::hover());
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(RADIUS_CONTROL),
        palette.bg,
    );
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(RADIUS_CONTROL),
        Stroke::new(1.0_f32, palette.border.gamma_multiply(0.8)),
        StrokeKind::Inside,
    );

    let enabled = ui.is_enabled();
    let mut changed = false;
    let mut x = rect.left() + inner_pad;
    let segment_height = height - inner_pad * 2.0;
    for (index, ((value, label), width)) in
        options.iter().zip(widths.iter()).enumerate()
    {
        let seg_rect = Rect::from_min_size(
            egui::pos2(x, rect.top() + inner_pad),
            Vec2::new(*width, segment_height),
        );
        x += *width + gap;
        let segment_id = container_response.id.with(("segment", index));
        let response = ui
            .interact(seg_rect, segment_id, Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let selected = *current == *value;
        if response.clicked() && !selected {
            *current = value.clone();
            changed = true;
        }

        let painter = ui.painter();
        if selected {
            painter.rect_filled(
                seg_rect.translate(Vec2::new(0.0, 1.0)),
                rounded(10.0),
                Color32::from_black_alpha(14),
            );
            painter.rect_filled(seg_rect, rounded(10.3), palette.blue);
        } else if response.hovered() {
            painter.rect_filled(
                seg_rect,
                rounded(10.0),
                palette.blue_soft.gamma_multiply(0.55),
            );
        }
        let text_color = if selected { Color32::WHITE } else { palette.ink };
        let galley = painter.layout_no_wrap(
            (*label).to_owned(),
            font.clone(),
            text_color,
        );
        let text_pos = seg_rect.center() - galley.size() * 0.5;
        painter.galley(text_pos, galley, text_color);

        response.widget_info(|| {
            WidgetInfo::selected(
                WidgetType::RadioButton,
                enabled,
                selected,
                *label,
            )
        });
    }

    changed
}

// ---------------------------------------------------------------------------
// Pills and buttons
// ---------------------------------------------------------------------------

/// Small tinted rounded status pill (e.g. "Running", "Stopped", warnings).
/// Text uses the base `color`; the pill background is a low-alpha tint of it.
pub(crate) fn status_pill(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
    color: Color32,
) -> Response {
    let _ = palette;
    let font = FontId::proportional(12.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, color);
    let padding = Vec2::new(10.0, 4.0);
    let desired = Vec2::new(
        (galley.size().x + padding.x * 2.0).max(24.0),
        (galley.size().y + padding.y * 2.0).max(22.0),
    );
    let (rect, response) = ui.allocate_exact_size(desired, Sense::hover());
    let radius = rounded(rect.height() * 0.5);
    ui.painter().rect_filled(rect, radius, color.gamma_multiply(0.15));
    let text_pos = rect.center() - galley.size() * 0.5;
    ui.painter().galley(text_pos, galley, color);
    response
}

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
}

struct ButtonPalette {
    fill: Color32,
    hover_fill: Color32,
    pressed_fill: Color32,
    text: Color32,
    stroke: Stroke,
}

fn button_palette(palette: Palette, kind: ButtonKind) -> ButtonPalette {
    match kind {
        ButtonKind::Primary => ButtonPalette {
            fill: palette.blue,
            hover_fill: palette.blue.lerp_to_gamma(Color32::WHITE, 0.12),
            pressed_fill: palette.blue.lerp_to_gamma(Color32::BLACK, 0.12),
            text: Color32::WHITE,
            stroke: Stroke::NONE,
        },
        ButtonKind::Secondary => ButtonPalette {
            fill: palette.card,
            hover_fill: palette.blue_soft,
            pressed_fill: palette.blue_soft.lerp_to_gamma(palette.blue, 0.12),
            text: palette.ink,
            stroke: Stroke::new(1.0_f32, palette.border),
        },
        ButtonKind::Danger => ButtonPalette {
            fill: palette.red,
            hover_fill: palette.red.lerp_to_gamma(Color32::WHITE, 0.12),
            pressed_fill: palette.red.lerp_to_gamma(Color32::BLACK, 0.12),
            text: Color32::WHITE,
            stroke: Stroke::NONE,
        },
    }
}

fn styled_button(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
    kind: ButtonKind,
) -> Response {
    let colors = button_palette(palette, kind);
    let font = FontId::proportional(14.0);
    let padding = Vec2::new(20.0, 11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, colors.text);
    let desired = Vec2::new(
        (galley.size().x + padding.x * 2.0).max(76.0),
        (galley.size().y + padding.y * 2.0).max(38.0),
    );
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    let focused = response.has_focus();
    let fill = if response.is_pointer_button_down_on() {
        colors.pressed_fill
    } else if response.hovered() || focused {
        colors.hover_fill
    } else {
        colors.fill
    };
    let radius = rounded(10.0);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    if colors.stroke.width > 0.0 {
        painter.rect_stroke(rect, radius, colors.stroke, StrokeKind::Inside);
    }
    if focused {
        painter.rect_stroke(
            rect.expand(2.0),
            rounded(12.0),
            Stroke::new(1.5_f32, palette.blue.gamma_multiply(0.7)),
            StrokeKind::Outside,
        );
    }
    let text_pos = rect.center() - galley.size() * 0.5;
    painter.galley(text_pos, galley, colors.text);

    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, text));
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Primary filled blue action button (white text).
pub(crate) fn primary_button(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
) -> Response {
    styled_button(ui, palette, text, ButtonKind::Primary)
}

/// Secondary card-colored button with subtle border.
pub(crate) fn secondary_button(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
) -> Response {
    styled_button(ui, palette, text, ButtonKind::Secondary)
}

/// Destructive red action button (white text).
pub(crate) fn danger_button(
    ui: &mut egui::Ui,
    palette: Palette,
    text: &str,
) -> Response {
    styled_button(ui, palette, text, ButtonKind::Danger)
}

/// Square painter-icon button with optional tooltip.
pub(crate) fn icon_button(
    ui: &mut egui::Ui,
    palette: Palette,
    kind: IconKind,
    tooltip: &str,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
    let hovered = response.hovered() || response.has_focus();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, rounded(10.0), palette.blue_soft);
    }
    let icon_color = if response.hovered() {
        palette.blue
    } else {
        palette.ink
    };
    paint_icon(ui, kind, rect.center(), 18.0, icon_color);
    let label = if tooltip.is_empty() { "Icon" } else { tooltip };
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, label));
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    if tooltip.is_empty() {
        response
    } else {
        response.on_hover_text(tooltip)
    }
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

/// Sidebar navigation row: painter icon + label + selected state.
/// Selected rows use a rounded `blue_soft` background and accent icon.
pub(crate) fn sidebar_item(
    ui: &mut egui::Ui,
    palette: Palette,
    kind: IconKind,
    label: &str,
    selected: bool,
) -> Response {
    let width = ui.available_width().max(120.0);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, 42.0), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, rounded(10.0), palette.blue_soft);
    } else if hovered {
        painter.rect_filled(rect, rounded(10.0), palette.card);
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(1.5),
            rounded(11.0),
            Stroke::new(1.5_f32, palette.blue.gamma_multiply(0.7)),
            StrokeKind::Outside,
        );
    }
    let icon_color = if selected {
        palette.blue
    } else if hovered {
        palette.ink
    } else {
        palette.muted
    };
    paint_icon(
        ui,
        kind,
        egui::pos2(rect.left() + 18.0, rect.center().y),
        18.0,
        icon_color,
    );
    let text_color = if selected { palette.blue } else { palette.ink };
    painter.text(
        egui::pos2(rect.left() + 36.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(14.0),
        text_color,
    );
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, label)
    });
    response.on_hover_cursor(CursorIcon::PointingHand)
}

// ---------------------------------------------------------------------------
// Painter icons
// ---------------------------------------------------------------------------

/// Vector icon kinds drawn by [`paint_icon`] (no emoji, no icon font).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // complete painter icon set; some kinds are covered by tests before first UI use
pub(crate) enum IconKind {
    Home,
    Features,
    Advanced,
    Diagnostics,
    About,
    Power,
    Play,
    Check,
    Warning,
    Refresh,
    Convert,
    External,
    Close,
    Translate,
    Keyboard,
    Shield,
    Trash,
}

/// Paints a simple vector icon centered at `center` with the given box `size`.
/// Uses only egui painter primitives so it is font/emoji independent.
pub(crate) fn paint_icon(
    ui: &egui::Ui,
    kind: IconKind,
    center: Pos2,
    size: f32,
    color: Color32,
) {
    let painter = ui.painter();
    let s = size * 0.5;
    let p = |x: f32, y: f32| egui::pos2(center.x + x * s, center.y + y * s);
    let stroke = Stroke::new((size * 0.09).max(1.5_f32), color);
    let thin = Stroke::new((size * 0.07).max(1.2_f32), color);

    match kind {
        IconKind::Home => {
            painter.line(
                vec![p(-0.82, -0.05), p(0.0, -0.78), p(0.82, -0.05)],
                stroke,
            );
            painter.line(
                vec![
                    p(-0.62, -0.17),
                    p(-0.62, 0.72),
                    p(0.62, 0.72),
                    p(0.62, -0.17),
                ],
                stroke,
            );
            painter.line(
                vec![
                    p(-0.18, 0.72),
                    p(-0.18, 0.25),
                    p(0.18, 0.25),
                    p(0.18, 0.72),
                ],
                thin,
            );
        }
        IconKind::Features => {
            let side = 0.62 * s;
            let radius = rounded(side * 0.28);
            for (dx, dy) in [
                (-0.4_f32, -0.4_f32),
                (0.4, -0.4),
                (-0.4, 0.4),
                (0.4, 0.4),
            ] {
                let rect =
                    Rect::from_center_size(p(dx, dy), Vec2::splat(side));
                painter.rect_filled(rect, radius, color);
            }
        }
        IconKind::Advanced => {
            for (y, knob_x) in [
                (-0.55_f32, -0.25_f32),
                (0.0, 0.3),
                (0.55, -0.05),
            ] {
                painter.line(vec![p(-0.8, y), p(knob_x - 0.28, y)], stroke);
                painter.line(vec![p(knob_x + 0.28, y), p(0.8, y)], stroke);
                painter.circle_filled(p(knob_x, y), 0.16 * s, color);
            }
        }
        IconKind::Diagnostics => {
            painter.line(
                vec![
                    p(-0.82, 0.08),
                    p(-0.42, 0.08),
                    p(-0.22, -0.55),
                    p(0.04, 0.62),
                    p(0.28, -0.14),
                    p(0.46, 0.08),
                    p(0.82, 0.08),
                ],
                stroke,
            );
        }
        IconKind::About => {
            painter.circle_stroke(center, 0.76 * s, stroke);
            painter.circle_filled(p(0.0, -0.34), 0.105 * s, color);
            painter.line(vec![p(0.0, -0.06), p(0.0, 0.45)], stroke);
        }
        IconKind::Power => {
            let radius = 0.62 * s;
            let arc = arc_points(
                center,
                radius,
                -PI / 2.0 + 0.55,
                -PI / 2.0 + TAU - 0.55,
                32,
            );
            painter.line(arc, stroke);
            painter.line(vec![p(0.0, -0.78), p(0.0, -0.08)], stroke);
        }
        IconKind::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![p(-0.5, -0.72), p(0.74, 0.0), p(-0.5, 0.72)],
                color,
                Stroke::NONE,
            ));
        }
        IconKind::Check => {
            painter.line(
                vec![p(-0.72, 0.06), p(-0.22, 0.54), p(0.78, -0.56)],
                stroke,
            );
        }
        IconKind::Warning => {
            painter.add(egui::Shape::closed_line(
                vec![p(0.0, -0.76), p(0.82, 0.66), p(-0.82, 0.66)],
                stroke,
            ));
            painter.line(vec![p(0.0, -0.32), p(0.0, 0.12)], stroke);
            painter.circle_filled(p(0.0, 0.36), 0.09 * s, color);
        }
        IconKind::Refresh => {
            let radius = 0.62 * s;
            let start = -PI * 0.85;
            let end = PI * 0.75;
            let arc = arc_points(center, radius, start, end, 28);
            painter.line(arc, stroke);
            let tip = p(end.cos() * 0.62, end.sin() * 0.62);
            let tangent = Vec2::new(-end.sin(), end.cos());
            let base = tip - tangent * (0.32 * s);
            let normal = Vec2::new(-tangent.y, tangent.x) * (0.22 * s);
            painter.line(vec![tip, base + normal], stroke);
            painter.line(vec![tip, base - normal], stroke);
        }
        IconKind::Convert => {
            painter.line(vec![p(-0.78, -0.3), p(0.78, -0.3)], stroke);
            painter.line(
                vec![p(0.44, -0.58), p(0.78, -0.3), p(0.44, -0.02)],
                stroke,
            );
            painter.line(vec![p(0.78, 0.32), p(-0.78, 0.32)], stroke);
            painter.line(
                vec![p(-0.44, 0.04), p(-0.78, 0.32), p(-0.44, 0.6)],
                stroke,
            );
        }
        IconKind::External => {
            painter.line(
                vec![
                    p(-0.34, -0.45),
                    p(-0.72, -0.45),
                    p(-0.72, 0.72),
                    p(0.55, 0.72),
                    p(0.55, 0.35),
                ],
                stroke,
            );
            painter.line(vec![p(-0.18, -0.18), p(0.74, -0.74)], stroke);
            painter.line(
                vec![p(0.28, -0.74), p(0.74, -0.74), p(0.74, -0.28)],
                stroke,
            );
        }
        IconKind::Close => {
            painter.line(vec![p(-0.65, -0.65), p(0.65, 0.65)], stroke);
            painter.line(vec![p(-0.65, 0.65), p(0.65, -0.65)], stroke);
        }
        IconKind::Translate => {
            painter.circle_stroke(center, 0.76 * s, stroke);
            painter.line(vec![p(-0.76, 0.0), p(0.76, 0.0)], thin);
            let meridian: Vec<Pos2> = (0..=28)
                .map(|index| {
                    let angle = (index as f32 / 28.0) * TAU;
                    p(0.36 * angle.sin(), -0.76 * angle.cos())
                })
                .collect();
            painter.line(meridian, thin);
        }
        IconKind::Keyboard => {
            let body = Rect::from_min_max(p(-0.85, -0.52), p(0.85, 0.52));
            painter.rect_stroke(
                body,
                rounded(s * 0.18),
                stroke,
                StrokeKind::Inside,
            );
            for x in [-0.56_f32, -0.28, 0.0, 0.28, 0.56] {
                painter.circle_filled(p(x, -0.2), 0.07 * s, color);
            }
            for x in [-0.42_f32, -0.14, 0.14, 0.42] {
                painter.circle_filled(p(x, 0.04), 0.07 * s, color);
            }
            painter.line(
                vec![p(-0.34, 0.28), p(0.34, 0.28)],
                Stroke::new((size * 0.1).max(1.5_f32), color),
            );
        }
        IconKind::Shield => {
            let outline = vec![
                p(0.0, -0.78),
                p(0.68, -0.55),
                p(0.68, 0.05),
                p(0.48, 0.48),
                p(0.0, 0.78),
                p(-0.48, 0.48),
                p(-0.68, 0.05),
                p(-0.68, -0.55),
            ];
            painter.add(egui::Shape::closed_line(outline, stroke));
            painter.line(vec![p(-0.3, 0.0), p(-0.08, 0.24), p(0.35, -0.22)], thin);
        }
        IconKind::Trash => {
            painter.line(vec![p(-0.68, -0.5), p(0.68, -0.5)], stroke);
            painter.line(
                vec![p(-0.24, -0.5), p(-0.24, -0.72), p(0.24, -0.72), p(0.24, -0.5)],
                stroke,
            );
            painter.line(
                vec![
                    p(-0.5, -0.5),
                    p(-0.42, 0.74),
                    p(0.42, 0.74),
                    p(0.5, -0.5),
                ],
                stroke,
            );
            painter.line(vec![p(-0.18, -0.24), p(-0.18, 0.48)], thin);
            painter.line(vec![p(0.18, -0.24), p(0.18, 0.48)], thin);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{DARK, LIGHT};

    #[test]
    fn tokens_match_soft_touch_scale() {
        assert_eq!(SPACING_XS, 6.0);
        assert_eq!(SPACING_SM, 10.0);
        assert_eq!(SPACING_MD, 16.0);
        assert_eq!(SPACING_LG, 20.0);
        assert_eq!(SPACING_XL, 28.0);
        assert_eq!(RADIUS_CONTROL, 12);
        assert_eq!(RADIUS_CARD, 16);
    }

    #[test]
    fn card_helpers_are_subtle_and_palette_driven() {
        let shadow = card_shadow();
        assert_eq!(shadow.offset, [0, 2]);
        assert!(shadow.blur <= 16);
        assert_eq!(shadow.spread, 0);
        assert!(shadow.color.a() < 64);

        for palette in [LIGHT, DARK] {
            let stroke = card_stroke(palette);
            assert_eq!(stroke.width, 1.0);
            // alpha applied through gamma_multiply (subtle, not fully opaque)
            assert!(stroke.color.a() > 0 && stroke.color.a() < 255);

            let frame = card_frame(palette);
            assert_eq!(frame.fill, palette.card);
            assert_eq!(frame.corner_radius, CornerRadius::same(RADIUS_CARD));
            assert_eq!(frame.inner_margin, Margin::same(20));
            assert_eq!(frame.shadow, card_shadow());
        }
    }

    #[test]
    fn lerp_color_interpolates_and_clamps() {
        let a = Color32::from_rgb(0, 0, 0);
        let b = Color32::from_rgb(100, 200, 100);
        assert_eq!(lerp_color(a, b, 0.0), a);
        assert_eq!(lerp_color(a, b, 1.0), b);
        assert_eq!(lerp_color(a, b, -1.0), a);
        assert_eq!(lerp_color(a, b, 2.0), b);
        let mid = lerp_color(a, b, 0.5);
        assert!(mid.r() > 0 && mid.r() < 100);
        assert!(mid.g() > 0 && mid.g() < 200);
    }

    #[test]
    fn arc_points_start_end_and_segment_count() {
        let center = egui::pos2(10.0, 20.0);
        let points = arc_points(center, 5.0, 0.0, PI, 4);
        assert_eq!(points.len(), 5);
        assert!((points[0].x - 15.0).abs() < 0.001);
        assert!((points[0].y - 20.0).abs() < 0.001);
        assert!((points[4].x - 5.0).abs() < 0.001);
        assert!((points[4].y - 20.0).abs() < 0.001);
        assert!((points[2].y - 25.0).abs() < 0.001);
    }

    #[test]
    fn widgets_paint_without_panicking_in_headless_context() {
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Choice {
            Light,
            Dark,
        }

        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let palette = LIGHT;
                let mut on = true;
                card(ui, palette, Some("Title"), |ui| {
                    let _ = section_heading(ui, palette, "Section");
                    let _ = hint_text(ui, palette, "Hint");
                    let _ = toggle_switch(ui, palette, &mut on);
                    let _ = toggle_row(ui, palette, "Label", &mut on);
                    let _ = toggle_row_with_hint(
                        ui,
                        palette,
                        "Hinted",
                        "Description",
                        &mut on,
                    );
                    let mut choice = Choice::Light;
                    let _ = segmented(
                        ui,
                        palette,
                        &mut choice,
                        &[(Choice::Light, "Light"), (Choice::Dark, "Dark")],
                    );
                    let _ = status_pill(ui, palette, "Running", palette.green);
                    let _ = primary_button(ui, palette, "Save");
                    let _ = secondary_button(ui, palette, "Cancel");
                    let _ = danger_button(ui, palette, "Remove");
                    let _ = icon_button(ui, palette, IconKind::Refresh, "Refresh");
                    for kind in [
                        IconKind::Home,
                        IconKind::Features,
                        IconKind::Advanced,
                        IconKind::Diagnostics,
                        IconKind::About,
                        IconKind::Power,
                        IconKind::Play,
                        IconKind::Check,
                        IconKind::Warning,
                        IconKind::Refresh,
                        IconKind::Convert,
                        IconKind::External,
                        IconKind::Close,
                        IconKind::Translate,
                        IconKind::Keyboard,
                        IconKind::Shield,
                        IconKind::Trash,
                    ] {
                        paint_icon(ui, kind, egui::pos2(20.0, 20.0), 18.0, palette.ink);
                    }
                    let _ = sidebar_item(ui, palette, IconKind::Home, "Home", true);
                });
            });
        });
    }
}
