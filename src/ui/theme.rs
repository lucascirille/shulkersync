//! Sistema visual e identidad de ShulkerSync (paleta End & Purpur, widgets y emblema vectorial).
//!
//! Centraliza colores, tipografía, tarjetas, botones, chevron vectorial (`Painter`), ícono de
//! ventana embebido y partículas del End para facilitar mantenimiento y reutilización white-label.

use egui::{
    Button, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, Response, RichText, Sense,
    Stroke, StrokeKind, TextStyle, Ui, Vec2, Visuals,
};

/// End Void — Main application background (`#111018`).
pub const END_VOID: Color32 = Color32::from_rgb(0x11, 0x10, 0x18);
/// Purpur Dark — Card / elevated surface background (`#1B1826`).
pub const PURPUR_DARK: Color32 = Color32::from_rgb(0x1B, 0x18, 0x26);
/// Slightly lifted surface for inputs, chips, and secondary buttons (`#242034`).
pub const PURPUR_ELEVATED: Color32 = Color32::from_rgb(0x24, 0x20, 0x34);
/// Shulker Shell — Borders and dividers (`#2E2842`).
pub const SHULKER_SHELL: Color32 = Color32::from_rgb(0x2E, 0x28, 0x42);

/// Shulker Violet — Primary accent (`#9B6BFF`).
pub const SHULKER_VIOLET: Color32 = Color32::from_rgb(0x9B, 0x6B, 0xFF);
/// Shulker Violet Hover (`#B18CFF`).
pub const SHULKER_VIOLET_HOVER: Color32 = Color32::from_rgb(0xB1, 0x8C, 0xFF);
/// Shulker Violet Active (`#7C4DFF`).
pub const SHULKER_VIOLET_ACTIVE: Color32 = Color32::from_rgb(0x7C, 0x4D, 0xFF);
/// Deep Shulker Shade for emblem shading (`#5B35B5`).
pub const SHULKER_DEEP: Color32 = Color32::from_rgb(0x5B, 0x35, 0xB5);

/// End Pearl — Primary text (`#EDE9F8`).
pub const END_PEARL: Color32 = Color32::from_rgb(0xED, 0xE9, 0xF8);
/// Purpur Mist — Secondary / muted text (`#9A92B2`).
pub const PURPUR_MIST: Color32 = Color32::from_rgb(0x9A, 0x92, 0xB2);

/// Ender Emerald — Synced / success state (`#34D399`).
pub const ENDER_EMERALD: Color32 = Color32::from_rgb(0x34, 0xD3, 0x99);
/// Chorus Amber — Warning state (`#FBBF24`).
pub const CHORUS_AMBER: Color32 = Color32::from_rgb(0xFB, 0xBF, 0x24);
/// Dragon Rose — Error state (`#F87171`).
pub const DRAGON_ROSE: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

pub const CARD_RADIUS: u8 = 10;
pub const CONTROL_RADIUS: u8 = 8;
pub const PILL_RADIUS: u8 = 12;
/// Ancho máximo de la columna principal para mantener legibilidad cómoda en pantallas anchas.
pub const MAX_CONTENT_WIDTH: f32 = 780.0;

/// Visual state reflected subtly by the Shulker Box vector emblem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmblemState {
    Idle,
    Working,
    Synced,
    Error,
}

/// Applies the ShulkerSync End/Purpur dark theme, typography scale, and breathable spacing.
pub fn apply_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = END_VOID;
    visuals.window_fill = PURPUR_DARK;
    visuals.extreme_bg_color = Color32::from_rgb(0x0D, 0x0C, 0x13);
    visuals.faint_bg_color = PURPUR_ELEVATED;
    visuals.override_text_color = Some(END_PEARL);
    visuals.hyperlink_color = SHULKER_VIOLET_HOVER;
    visuals.warn_fg_color = CHORUS_AMBER;
    visuals.error_fg_color = DRAGON_ROSE;

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x9B, 0x6B, 0xFF, 0x55);
    visuals.selection.stroke = Stroke::new(1.0, SHULKER_VIOLET);

    visuals.widgets.noninteractive.bg_fill = PURPUR_DARK;
    visuals.widgets.noninteractive.weak_bg_fill = PURPUR_DARK;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, SHULKER_SHELL);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, END_PEARL);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(CONTROL_RADIUS);

    visuals.widgets.inactive.bg_fill = PURPUR_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = PURPUR_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, SHULKER_SHELL);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, END_PEARL);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(CONTROL_RADIUS);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x2D, 0x27, 0x42);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x2D, 0x27, 0x42);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, SHULKER_VIOLET);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.2, END_PEARL);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(CONTROL_RADIUS);

    visuals.widgets.active.bg_fill = SHULKER_VIOLET_ACTIVE;
    visuals.widgets.active.weak_bg_fill = SHULKER_VIOLET_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, SHULKER_VIOLET_HOVER);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, END_PEARL);
    visuals.widgets.active.corner_radius = CornerRadius::same(CONTROL_RADIUS);

    visuals.widgets.open.bg_fill = PURPUR_ELEVATED;
    visuals.widgets.open.weak_bg_fill = PURPUR_ELEVATED;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, SHULKER_VIOLET);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, END_PEARL);
    visuals.widgets.open.corner_radius = CornerRadius::same(CONTROL_RADIUS);

    visuals.window_corner_radius = CornerRadius::same(CARD_RADIUS);
    visuals.window_stroke = Stroke::new(1.0, SHULKER_SHELL);
    visuals.menu_corner_radius = CornerRadius::same(CONTROL_RADIUS);

    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(10.0, 8.0);
        style.spacing.button_padding = Vec2::new(14.0, 9.0);
        style.spacing.window_margin = Margin::same(16);
        style.spacing.interact_size.y = 32.0;

        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(20.0));
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(12.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(12.0));
    });
}

/// Standard rounded card container using Purpur Dark surface and Shulker Shell border.
pub fn card_frame() -> Frame {
    Frame::new()
        .fill(PURPUR_DARK)
        .stroke(Stroke::new(1.0, SHULKER_SHELL))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(16, 14))
}

/// Mezcla linealmente dos colores opacos para tintar superficies oscuras sin sangrado del fondo.
#[must_use]
fn blend_rgb(base: Color32, tint: Color32, weight: f32) -> Color32 {
    let w = weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let r = (f32::from(base.r()) * inv + f32::from(tint.r()) * w).round() as u8;
    let g = (f32::from(base.g()) * inv + f32::from(tint.g()) * w).round() as u8;
    let b = (f32::from(base.b()) * inv + f32::from(tint.b()) * w).round() as u8;
    Color32::from_rgb(r, g, b)
}

/// Tinted banner container with an opaque dark base so background glow never washes out text.
pub fn banner_frame(accent: Color32) -> Frame {
    let fill = blend_rgb(PURPUR_DARK, accent, 0.10);
    let border = blend_rgb(SHULKER_SHELL, accent, 0.45);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin {
            left: 16,
            right: 14,
            top: 10,
            bottom: 10,
        })
}

/// Renders a high-contrast callout banner with an opaque tinted surface and a crisp left accent bar.
pub fn show_banner(ui: &mut Ui, accent: Color32, add_contents: impl FnOnce(&mut Ui)) {
    let response = banner_frame(accent).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        add_contents(ui);
    });

    let rect = response.response.rect;
    if rect.height() > 14.0 {
        let bar_rect = Rect::from_min_max(
            Pos2::new(rect.left() + 4.0, rect.top() + 6.0),
            Pos2::new(rect.left() + 7.5, rect.bottom() - 6.0),
        );
        ui.painter()
            .rect_filled(bar_rect, CornerRadius::same(2), accent);
    }
}

/// Grounded dark frame for the sticky bottom action bar.
pub fn sticky_footer_frame() -> Frame {
    Frame::new()
        .fill(PURPUR_DARK)
        .inner_margin(Margin::symmetric(16, 12))
}

/// Primary Shulker Violet action button with generous vertical padding and hover/active feedback.
pub fn primary_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    ui.scope(|ui| {
        let widgets = &mut ui.style_mut().visuals.widgets;
        widgets.inactive.weak_bg_fill = SHULKER_VIOLET;
        widgets.inactive.bg_fill = SHULKER_VIOLET;
        widgets.inactive.bg_stroke = Stroke::new(1.0, SHULKER_VIOLET_HOVER);

        widgets.hovered.weak_bg_fill = SHULKER_VIOLET_HOVER;
        widgets.hovered.bg_fill = SHULKER_VIOLET_HOVER;
        widgets.hovered.bg_stroke = Stroke::new(1.0, END_PEARL);

        widgets.active.weak_bg_fill = SHULKER_VIOLET_ACTIVE;
        widgets.active.bg_fill = SHULKER_VIOLET_ACTIVE;
        widgets.active.bg_stroke = Stroke::new(1.0, SHULKER_VIOLET_HOVER);

        let text = RichText::new(label)
            .strong()
            .size(14.5)
            .color(if enabled { END_PEARL } else { PURPUR_MIST });

        ui.add_enabled(
            enabled,
            Button::new(text)
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .min_size(Vec2::new(136.0, 38.0)),
        )
    })
    .inner
}

/// Secondary button styled in Purpur Elevated with Shulker Shell border.
pub fn secondary_button(ui: &mut Ui, label: &str, enabled: bool) -> Response {
    let text = RichText::new(label)
        .size(13.5)
        .color(if enabled { END_PEARL } else { PURPUR_MIST });
    ui.add_enabled(
        enabled,
        Button::new(text)
            .fill(PURPUR_ELEVATED)
            .stroke(Stroke::new(1.0, SHULKER_SHELL))
            .corner_radius(CornerRadius::same(CONTROL_RADIUS))
            .min_size(Vec2::new(96.0, 38.0)),
    )
}

/// Compact rounded pill badge for versions or launcher mode chips.
pub fn pill_badge(ui: &mut Ui, text: &str, accent: Color32) {
    let bg = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 34);
    let border = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 120);

    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(PILL_RADIUS))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).strong().color(accent));
        });
}

/// Draws a crisp anti-aliased vector heart using `egui::Painter` (no Unicode glyph dependency).
pub fn draw_heart(ui: &mut Ui, size: f32, color: Color32) {
    let (rect, _response) = ui.allocate_exact_size(Vec2::new(size, size), Sense::hover());
    let painter = ui.painter();
    let c = rect.center();
    let r = size * 0.255;

    let left_lobe = Pos2::new(c.x - r * 0.92, c.y - r * 0.42);
    let right_lobe = Pos2::new(c.x + r * 0.92, c.y - r * 0.42);
    painter.circle_filled(left_lobe, r, color);
    painter.circle_filled(right_lobe, r, color);

    let body = vec![
        Pos2::new(c.x - r * 1.84, c.y - r * 0.05),
        Pos2::new(c.x, c.y - r * 0.52),
        Pos2::new(c.x + r * 1.84, c.y - r * 0.05),
        Pos2::new(c.x, c.y + r * 1.82),
    ];
    painter.add(egui::Shape::convex_polygon(body, color, Stroke::NONE));
}

/// Renders the discrete footer creator signature flush-right alongside the application version.
pub fn draw_creator_signature(ui: &mut Ui, app_name: &str, version: &str) {
    let subtle = Color32::from_rgba_unmultiplied(
        PURPUR_MIST.r(),
        PURPUR_MIST.g(),
        PURPUR_MIST.b(),
        200,
    );
    let divider = Color32::from_rgba_unmultiplied(
        PURPUR_MIST.r(),
        PURPUR_MIST.g(),
        PURPUR_MIST.b(),
        110,
    );

    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            RichText::new(format!("{app_name} v{version}"))
                .small()
                .color(PURPUR_MIST),
        );
        ui.label(RichText::new("|").small().color(divider));
        ui.label(RichText::new("· enjoy").small().color(subtle));
        draw_heart(ui, 11.0, DRAGON_ROSE);
        ui.label(RichText::new("By: Neit").small().color(subtle));
    });
}

/// Draws a crisp vector chevron (`>` when collapsed, `v` when expanded) without relying on Unicode glyphs.
pub fn draw_chevron(ui: &mut Ui, expanded: bool, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::click());
    let painter = ui.painter();
    let c = rect.center();
    let stroke = Stroke::new(1.8, color);

    if expanded {
        // Downward chevron (v)
        let left = Pos2::new(c.x - 4.0, c.y - 2.0);
        let tip = Pos2::new(c.x, c.y + 2.5);
        let right = Pos2::new(c.x + 4.0, c.y - 2.0);
        painter.line_segment([left, tip], stroke);
        painter.line_segment([tip, right], stroke);
    } else {
        // Rightward chevron (>)
        let top = Pos2::new(c.x - 2.0, c.y - 4.0);
        let tip = Pos2::new(c.x + 2.5, c.y);
        let bottom = Pos2::new(c.x - 2.0, c.y + 4.0);
        painter.line_segment([top, tip], stroke);
        painter.line_segment([tip, bottom], stroke);
    }

    response
}

/// Draws subtle, slow-drifting End/Shulker ambient particles behind the UI cards.
pub fn draw_end_particles_background(ui: &Ui, rect: Rect) {
    let time = ui.ctx().input(|i| i.time) as f32;
    let painter = ui.painter();

    // Soft top-center ambient violet radial glow
    let glow_center = Pos2::new(rect.center().x, rect.top() + rect.height() * 0.14);
    let glow_radius = rect.width().max(rect.height()) * 0.42;
    for (scale, alpha) in [(1.0f32, 10u8), (0.65, 14), (0.35, 18)] {
        painter.circle_filled(
            glow_center,
            glow_radius * scale,
            Color32::from_rgba_unmultiplied(0x9B, 0x6B, 0xFF, alpha),
        );
    }

    // 16 deterministic drifting End motes (small diamond/square sparks like Minecraft End particles)
    const PARTICLE_COUNT: usize = 16;
    for idx in 0..PARTICLE_COUNT {
        let seed = (idx as f32 + 1.0) * 1.618_034;
        let x_base = ((seed * 43.7).fract()).clamp(0.04, 0.96);
        let speed = 0.018 + (seed * 7.3).fract() * 0.022;
        let phase = (seed * 19.1).fract();
        let y_frac = 1.0 - ((time * speed + phase) % 1.0);
        let sway = ((time * (0.6 + (idx % 4) as f32 * 0.18) + seed * 5.0).sin()) * 14.0;

        let pos = Pos2::new(
            rect.left() + rect.width() * x_base + sway,
            rect.top() + rect.height() * y_frac,
        );

        // Smooth fade in at bottom and fade out at top, plus gentle twinkle
        let edge_fade = (y_frac * 5.0).min(1.0) * ((1.0 - y_frac) * 5.0).min(1.0);
        let twinkle = 0.55 + 0.45 * (time * 2.2 + seed * 9.0).sin();
        let alpha = (edge_fade * twinkle * 70.0).clamp(0.0, 90.0) as u8;
        if alpha < 4 {
            continue;
        }

        let size = 1.8 + (idx % 3) as f32 * 0.9;
        let color = if idx % 3 == 0 {
            Color32::from_rgba_unmultiplied(0xED, 0xE9, 0xF8, alpha)
        } else {
            Color32::from_rgba_unmultiplied(0xB1, 0x8C, 0xFF, alpha)
        };

        let mote = Rect::from_center_size(pos, Vec2::splat(size * 2.0));
        painter.rect_filled(mote, CornerRadius::same(1), color);
    }

    // Repaint gently (~30fps) so ambient motion stays buttery smooth with negligible CPU usage
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
}

/// Smooth rounded progress bar tinted with Shulker Violet with eased interpolation and shimmer.
pub fn shulker_progress_bar(ui: &mut Ui, progress: f32, active: bool) {
    let target = progress.clamp(0.0, 1.0);
    let clamped = ui
        .ctx()
        .animate_value_with_time(ui.scope_id().with("shulker_progress_ease"), target, 0.22);
    let desired = Vec2::new(ui.available_width(), 10.0);
    let (rect, _response) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter();

    let radius = CornerRadius::same(5);
    painter.rect_filled(rect, radius, PURPUR_ELEVATED);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, SHULKER_SHELL), StrokeKind::Inside);

    let time = ui.ctx().input(|i| i.time) as f32;

    if active && target <= 0.01 {
        // Subtle animated indeterminate shimmer while waiting on network/NeoForge.
        let pulse = (time * 1.1) % 1.4 - 0.2;
        let seg_w = rect.width() * 0.28;
        let left = (rect.left() + rect.width() * pulse).clamp(rect.left(), rect.right());
        let right = (left + seg_w).min(rect.right());
        if right > left {
            let bar_rect = Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom()));
            painter.rect_filled(bar_rect, radius, SHULKER_VIOLET);
        }
        ui.ctx().request_repaint();
    } else if clamped > 0.001 {
        let fill_right = rect.left() + rect.width() * clamped;
        let fill_rect = Rect::from_min_max(rect.min, Pos2::new(fill_right, rect.bottom()));
        let fill_color = if target >= 0.999 && !active {
            ENDER_EMERALD
        } else {
            SHULKER_VIOLET
        };
        painter.rect_filled(fill_rect, radius, fill_color);

        // Animated light sheen sweeping across active progress bar
        if active && fill_rect.width() > 24.0 {
            let sweep = (time * 0.9) % 1.4 - 0.2;
            let sheen_w = (fill_rect.width() * 0.25).clamp(18.0, 64.0);
            let s_left = (fill_rect.left() + fill_rect.width() * sweep).max(fill_rect.left());
            let s_right = (s_left + sheen_w).min(fill_rect.right());
            if s_right > s_left {
                let sheen_rect =
                    Rect::from_min_max(Pos2::new(s_left, fill_rect.top()), Pos2::new(s_right, fill_rect.bottom()));
                painter.rect_filled(
                    sheen_rect,
                    radius,
                    Color32::from_rgba_unmultiplied(0xED, 0xE9, 0xF8, 65),
                );
            }
            ui.ctx().request_repaint();
        }
    }
}

/// Draws the minimalist geometric Shulker Box vector emblem using `egui::Painter`.
///
/// Reflects the current state subtly:
/// - `Idle`: gently levitating closed violet shell with central seam & clasp.
/// - `Working`: parted lid revealing a glowing End Pearl core and orbiting End sparkles.
/// - `Synced`: levitating shell with soft Ender Emerald aura and check badge.
/// - `Error`: shell with a Dragon Rose alert indicator.
pub fn draw_shulker_emblem(ui: &mut Ui, size: f32, state: EmblemState) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let painter = ui.painter();
    let t = ui.ctx().input(|i| i.time) as f32;

    // Gentle levitation bob (classic Shulker feel)
    let bob_y = match state {
        EmblemState::Error => 0.0,
        EmblemState::Working => (t * 3.2).sin() * (size * 0.03),
        EmblemState::Idle | EmblemState::Synced => (t * 1.8).sin() * (size * 0.025),
    };

    // Subtle pulsing aura behind the emblem
    let aura_pulse = 0.5 + 0.5 * (t * 2.2).sin();
    let aura_color = match state {
        EmblemState::Synced => Color32::from_rgba_unmultiplied(0x34, 0xD3, 0x99, 26 + (aura_pulse * 18.0) as u8),
        EmblemState::Error => Color32::from_rgba_unmultiplied(0xF8, 0x71, 0x71, 30),
        EmblemState::Working => Color32::from_rgba_unmultiplied(0xB1, 0x8C, 0xFF, 38 + (aura_pulse * 26.0) as u8),
        EmblemState::Idle => Color32::from_rgba_unmultiplied(0x9B, 0x6B, 0xFF, 22 + (aura_pulse * 14.0) as u8),
    };
    painter.circle_filled(rect.center() + Vec2::new(0.0, bob_y), size * 0.48, aura_color);

    let pad = size * 0.10;
    let body = rect.shrink(pad).translate(Vec2::new(0.0, bob_y));
    let corner = CornerRadius::same((size * 0.14).round().clamp(4.0, 12.0) as u8);

    // Subtle lift when working to suggest the Shulker lid opening.
    let lid_lift = if state == EmblemState::Working {
        ui.ctx().request_repaint();
        size * (0.07 + 0.028 * (t * 4.2).sin())
    } else {
        0.0
    };

    let mid_y = body.center().y;
    let bottom_rect = Rect::from_min_max(Pos2::new(body.left(), mid_y), body.max);
    let top_rect = Rect::from_min_max(
        Pos2::new(body.left(), body.top() - lid_lift),
        Pos2::new(body.right(), mid_y - lid_lift * 0.35),
    );

    // Glowing inner core & orbiting End sparkles when working.
    if state == EmblemState::Working {
        let core_center = Pos2::new(body.center().x, mid_y - lid_lift * 0.25);
        painter.circle_filled(
            core_center,
            size * 0.17,
            Color32::from_rgba_unmultiplied(0xED, 0xE9, 0xF8, 0x66),
        );
        painter.circle_filled(core_center, size * 0.095, END_PEARL);

        for i in 0..3 {
            let angle = t * 2.8 + (i as f32) * std::f32::consts::TAU / 3.0;
            let orbit = Pos2::new(
                rect.center().x + angle.cos() * size * 0.44,
                rect.center().y + bob_y + angle.sin() * size * 0.22,
            );
            painter.circle_filled(orbit, 2.2, END_PEARL);
        }
    }

    // Bottom shell half (deeper purpur shade)
    painter.rect_filled(bottom_rect, corner, SHULKER_DEEP);
    painter.rect_stroke(
        bottom_rect,
        corner,
        Stroke::new(1.5, SHULKER_VIOLET_HOVER),
        StrokeKind::Inside,
    );

    // Top shell lid (primary Shulker Violet)
    painter.rect_filled(top_rect, corner, SHULKER_VIOLET);
    painter.rect_stroke(
        top_rect,
        corner,
        Stroke::new(1.5, END_PEARL.linear_multiply(0.85)),
        StrokeKind::Inside,
    );

    // Top-left geometric highlight bevel
    let highlight_rect = Rect::from_min_max(
        Pos2::new(top_rect.left() + size * 0.10, top_rect.top() + size * 0.08),
        Pos2::new(top_rect.right() - size * 0.10, top_rect.top() + size * 0.18),
    );
    painter.rect_filled(
        highlight_rect,
        CornerRadius::same(3),
        Color32::from_rgba_unmultiplied(0xED, 0xE9, 0xF8, 0x45),
    );

    // Central horizontal seam & geometric Shulker clasp when closed
    if state != EmblemState::Working {
        painter.line_segment(
            [Pos2::new(body.left() + 2.0, mid_y), Pos2::new(body.right() - 2.0, mid_y)],
            Stroke::new(2.0, END_VOID),
        );
        let clasp = Rect::from_center_size(
            Pos2::new(body.center().x, mid_y),
            Vec2::new(size * 0.20, size * 0.14),
        );
        painter.rect_filled(clasp, CornerRadius::same(3), END_PEARL);
        painter.rect_stroke(
            clasp,
            CornerRadius::same(3),
            Stroke::new(1.0, END_VOID),
            StrokeKind::Inside,
        );
    }

    // Status corner badge for Synced / Error
    let badge_center = Pos2::new(rect.right() - size * 0.17, rect.bottom() - size * 0.17);
    let badge_radius = size * 0.17;
    match state {
        EmblemState::Synced => {
            painter.circle_filled(badge_center, badge_radius + 1.5, END_VOID);
            painter.circle_filled(badge_center, badge_radius, ENDER_EMERALD);
            let r = badge_radius * 0.55;
            let p1 = Pos2::new(badge_center.x - r * 0.85, badge_center.y + r * 0.05);
            let p2 = Pos2::new(badge_center.x - r * 0.15, badge_center.y + r * 0.75);
            let p3 = Pos2::new(badge_center.x + r * 0.90, badge_center.y - r * 0.65);
            painter.line_segment([p1, p2], Stroke::new(2.0, END_VOID));
            painter.line_segment([p2, p3], Stroke::new(2.0, END_VOID));
        }
        EmblemState::Error => {
            painter.circle_filled(badge_center, badge_radius + 1.5, END_VOID);
            painter.circle_filled(badge_center, badge_radius, DRAGON_ROSE);
            let r = badge_radius * 0.45;
            painter.line_segment(
                [
                    Pos2::new(badge_center.x - r, badge_center.y - r),
                    Pos2::new(badge_center.x + r, badge_center.y + r),
                ],
                Stroke::new(2.0, END_VOID),
            );
            painter.line_segment(
                [
                    Pos2::new(badge_center.x + r, badge_center.y - r),
                    Pos2::new(badge_center.x - r, badge_center.y + r),
                ],
                Stroke::new(2.0, END_VOID),
            );
        }
        EmblemState::Idle | EmblemState::Working => {}
    }
}

const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

/// Decodes the embedded ShulkerSync PNG into an [`egui::IconData`] for the native OS window/taskbar.
#[must_use]
pub fn app_window_icon() -> Option<egui::IconData> {
    let decoded = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (width, height) = decoded.dimensions();
    Some(egui::IconData {
        rgba: decoded.into_raw(),
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_window_icon_decodes_cleanly() {
        let icon = app_window_icon().expect("embedded icon.png must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn palette_matches_spec_hex_values() {
        assert_eq!(END_VOID, Color32::from_rgb(0x11, 0x10, 0x18));
        assert_eq!(PURPUR_DARK, Color32::from_rgb(0x1B, 0x18, 0x26));
        assert_eq!(SHULKER_SHELL, Color32::from_rgb(0x2E, 0x28, 0x42));
        assert_eq!(SHULKER_VIOLET, Color32::from_rgb(0x9B, 0x6B, 0xFF));
        assert_eq!(SHULKER_VIOLET_HOVER, Color32::from_rgb(0xB1, 0x8C, 0xFF));
        assert_eq!(SHULKER_VIOLET_ACTIVE, Color32::from_rgb(0x7C, 0x4D, 0xFF));
        assert_eq!(END_PEARL, Color32::from_rgb(0xED, 0xE9, 0xF8));
        assert_eq!(PURPUR_MIST, Color32::from_rgb(0x9A, 0x92, 0xB2));
        assert_eq!(ENDER_EMERALD, Color32::from_rgb(0x34, 0xD3, 0x99));
        assert_eq!(CHORUS_AMBER, Color32::from_rgb(0xFB, 0xBF, 0x24));
        assert_eq!(DRAGON_ROSE, Color32::from_rgb(0xF8, 0x71, 0x71));
    }

    #[test]
    fn apply_theme_configures_dark_visuals() {
        let ctx = egui::Context::default();
        apply_theme(&ctx);
        let visuals = ctx.style_of(egui::Theme::Dark).visuals.clone();
        assert!(visuals.dark_mode);
        assert_eq!(visuals.panel_fill, END_VOID);
        assert_eq!(visuals.window_fill, PURPUR_DARK);
    }
}
