//! Studio Obsidian design system & HiDPI vector icons for `coop-launcher`.
//!
//! Pure `egui::Painter` vector graphics and reusable layout primitives with
//! zero external icon/theme crate dependencies (builds cleanly `--offline`).

use std::f32::consts::TAU;

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

// ---- Studio Obsidian color tokens ----

pub const BG_APP: Color32 = Color32::from_rgb(13, 13, 24);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(20, 19, 35);
pub const BG_TOPBAR: Color32 = Color32::from_rgb(18, 17, 31);
pub const BG_CARD: Color32 = Color32::from_rgb(28, 27, 46);
pub const BG_SUBCARD: Color32 = Color32::from_rgb(21, 21, 37);
pub const BG_SURFACE: Color32 = Color32::from_rgb(44, 41, 66);
pub const BG_HOVER: Color32 = Color32::from_rgb(62, 54, 87);
pub const BG_ACTIVE: Color32 = Color32::from_rgb(43, 55, 80);
pub const BG_TERMINAL: Color32 = Color32::from_rgb(9, 12, 18);

pub const BORDER_HAIRLINE: Color32 = Color32::from_rgb(47, 43, 66);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(62, 57, 86);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(56, 70, 99);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 250);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(163, 177, 204);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(156, 153, 183);

pub const ACCENT_BLUE: Color32 = Color32::from_rgb(94, 232, 220);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(102, 235, 169);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const ACCENT_VIOLET: Color32 = Color32::from_rgb(252, 138, 187);
pub const STATUS_GRAY: Color32 = Color32::from_rgb(100, 116, 139);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Logo,
    Play,
    Characters,
    World,
    Bot,
    Settings,
    Logs,
}

/// Applies the Studio Obsidian dark theme globally to the `egui::Context`.
pub fn apply_studio_theme(ctx: &egui::Context) {
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.spacing.item_spacing = vec2(9.0, 7.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.spacing.window_margin = Margin::same(14);
        style.spacing.slider_width = 140.0;
        style.spacing.combo_height = 240.0;
        style.spacing.scroll.bar_width = 7.0;
        style.spacing.scroll.floating = true;
    });

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CARD;
    visuals.window_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.extreme_bg_color = BG_TERMINAL;
    visuals.faint_bg_color = BG_SUBCARD;

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = BG_SURFACE;
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);

    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);

    visuals.widgets.active.bg_fill = BG_ACTIVE;
    visuals.widgets.active.weak_bg_fill = BG_ACTIVE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);

    visuals.widgets.open.bg_fill = BG_HOVER;
    visuals.widgets.open.weak_bg_fill = BG_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_BLUE);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.open.corner_radius = CornerRadius::same(7);

    visuals.selection.bg_fill = ACCENT_BLUE.linear_multiply(0.24);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_BLUE);
    ctx.set_visuals(visuals);
}

/// Primary elevated content card (`12 px` radius, generous internal margin).
pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(16, 14))
}

/// Nested inset sub-card used inside a primary card to group related controls.
pub fn subcard_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_SUBCARD)
        .stroke(Stroke::new(1.0, BORDER_HAIRLINE))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(12, 10))
}

/// Draws a crisp HiDPI vector icon centered inside `rect`.
pub fn draw_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.5;
    let stroke = Stroke::new((r * 0.21).clamp(1.3, 2.2), color);

    match icon {
        Icon::Logo => {
            // Interlocking co-op rings in sky blue + emerald with bright center spark.
            let ring_r = r * 0.54;
            let dx = r * 0.30;
            painter.circle_stroke(pos2(c.x - dx, c.y), ring_r, Stroke::new(2.0, ACCENT_BLUE));
            painter.circle_stroke(pos2(c.x + dx, c.y), ring_r, Stroke::new(2.0, ACCENT_GREEN));
            painter.circle_filled(c, r * 0.16, TEXT_PRIMARY);
        }
        Icon::Play => {
            let pts = vec![
                pos2(c.x - r * 0.42, c.y - r * 0.58),
                pos2(c.x + r * 0.62, c.y),
                pos2(c.x - r * 0.42, c.y + r * 0.58),
            ];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Characters => {
            // Head + shoulders arc.
            painter.circle_stroke(pos2(c.x, c.y - r * 0.34), r * 0.30, stroke);
            let mut arc = Vec::with_capacity(9);
            for i in 0..=8 {
                let t = i as f32 / 8.0;
                let a = std::f32::consts::PI * (1.0 + t);
                arc.push(pos2(c.x + a.cos() * r * 0.66, c.y + r * 0.72 + a.sin() * r * 0.44));
            }
            painter.add(egui::Shape::line(arc, stroke));
        }
        Icon::World => {
            painter.circle_stroke(c, r * 0.72, stroke);
            painter.line_segment([pos2(c.x - r * 0.72, c.y), pos2(c.x + r * 0.72, c.y)], stroke);
            let mut meridian = Vec::with_capacity(13);
            for i in 0..=12 {
                let a = (i as f32 / 12.0) * TAU;
                meridian.push(pos2(c.x + a.cos() * r * 0.34, c.y + a.sin() * r * 0.72));
            }
            painter.add(egui::Shape::line(meridian, stroke));
        }
        Icon::Bot => {
            let box_rect = Rect::from_center_size(pos2(c.x, c.y + r * 0.12), vec2(r * 1.44, r * 1.10));
            painter.rect_stroke(box_rect, CornerRadius::same(3), stroke, StrokeKind::Middle);
            painter.line_segment([pos2(c.x, box_rect.top()), pos2(c.x, c.y - r * 0.76)], stroke);
            painter.circle_filled(pos2(c.x, c.y - r * 0.80), r * 0.14, color);
            painter.circle_filled(pos2(c.x - r * 0.28, c.y + r * 0.12), r * 0.13, color);
            painter.circle_filled(pos2(c.x + r * 0.28, c.y + r * 0.12), r * 0.13, color);
        }
        Icon::Settings => {
            painter.circle_stroke(c, r * 0.34, stroke);
            painter.circle_stroke(c, r * 0.64, Stroke::new(stroke.width * 0.85, color));
            for i in 0..6 {
                let a = (i as f32 / 6.0) * TAU;
                let p1 = pos2(c.x + a.cos() * r * 0.64, c.y + a.sin() * r * 0.64);
                let p2 = pos2(c.x + a.cos() * r * 0.88, c.y + a.sin() * r * 0.88);
                painter.line_segment([p1, p2], stroke);
            }
        }
        Icon::Logs => {
            let box_rect = Rect::from_center_size(c, vec2(r * 1.56, r * 1.24));
            painter.rect_stroke(box_rect, CornerRadius::same(3), stroke, StrokeKind::Middle);
            let pts = vec![
                pos2(c.x - r * 0.42, c.y - r * 0.24),
                pos2(c.x - r * 0.12, c.y),
                pos2(c.x - r * 0.42, c.y + r * 0.24),
            ];
            painter.add(egui::Shape::line(pts, stroke));
            painter.line_segment([pos2(c.x + r * 0.04, c.y + r * 0.24), pos2(c.x + r * 0.46, c.y + r * 0.24)], stroke);
        }
    }
}

/// Full-width modern sidebar navigation item with active left accent bar and optional dot indicator.
pub fn sidebar_nav_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool, dot: Option<Color32>) -> Response {
    let desired = vec2(ui.available_width(), 38.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = resp.hovered();

    let (bg, border, fg, icon_col) = if selected {
        (
            ACCENT_BLUE.linear_multiply(0.14),
            Stroke::new(1.0, ACCENT_BLUE.linear_multiply(0.38)),
            TEXT_PRIMARY,
            ACCENT_BLUE,
        )
    } else if hovered {
        (BG_SURFACE.linear_multiply(0.85), Stroke::NONE, TEXT_PRIMARY, TEXT_PRIMARY)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, TEXT_SECONDARY, TEXT_MUTED)
    };

    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(8), bg, border, StrokeKind::Inside);

    if selected {
        let bar = Rect::from_min_max(
            pos2(rect.left() + 2.0, rect.top() + 8.0),
            pos2(rect.left() + 5.0, rect.bottom() - 8.0),
        );
        painter.rect_filled(bar, CornerRadius::same(2), ACCENT_BLUE);
    }

    let icon_rect = Rect::from_center_size(pos2(rect.left() + 23.0, rect.center().y), vec2(15.0, 15.0));
    draw_icon(painter, icon_rect, icon, icon_col);

    painter.text(
        pos2(rect.left() + 40.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        fg,
    );

    if let Some(dcol) = dot {
        painter.circle_filled(pos2(rect.right() - 14.0, rect.center().y), 4.0, dcol);
    }

    resp
}

/// Compact rounded badge pill, optionally prefixed with a live status dot.
pub fn status_pill(ui: &mut Ui, text: &str, color: Color32, with_dot: bool) {
    egui::Frame::new()
        .fill(color.linear_multiply(0.14))
        .stroke(Stroke::new(1.0, color.linear_multiply(0.45)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if with_dot {
                    let (r, _) = ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 3.5, color);
                }
                ui.label(RichText::new(text).small().strong().color(color));
            });
        });
}

/// Section title with optional muted description underneath.
pub fn section_header(ui: &mut Ui, title: &str, subtitle: Option<&str>) {
    ui.label(RichText::new(title).size(15.0).strong().color(TEXT_PRIMARY));
    if let Some(sub) = subtitle {
        ui.label(RichText::new(sub).small().color(TEXT_MUTED));
    }
}

/// High-emphasis solid action button (used sparingly for the primary Start/Stop CTA).
pub fn solid_button(ui: &mut Ui, label: &str, bg: Color32, fg: Color32, min_size: Vec2) -> Response {
    let btn = egui::Button::new(RichText::new(label).size(13.5).strong().color(fg))
        .fill(bg)
        .stroke(Stroke::new(1.0, bg))
        .corner_radius(CornerRadius::same(8))
        .min_size(min_size);
    ui.add(btn)
}

/// Tasteful dark-tinted button with a colored accent outline (clean alternative to harsh neon fills).
pub fn tinted_button(ui: &mut Ui, label: &str, accent: Color32, min_size: Vec2) -> Response {
    let btn = egui::Button::new(RichText::new(label).strong().color(TEXT_PRIMARY))
        .fill(accent.linear_multiply(0.15))
        .stroke(Stroke::new(1.0, accent.linear_multiply(0.65)))
        .corner_radius(CornerRadius::same(7))
        .min_size(min_size);
    ui.add(btn)
}

/// Sleek horizontal pool/health progress meter with automatic color coding.
pub fn pool_meter(ui: &mut Ui, label: &str, pct: Option<u8>) {
    let val = pct.unwrap_or(0).min(100);
    let col = match pct {
        None => STATUS_GRAY,
        Some(p) if p >= 80 => ACCENT_RED,
        Some(p) if p >= 65 => ACCENT_AMBER,
        Some(_) => ACCENT_GREEN,
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).small().color(TEXT_SECONDARY));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let txt = pct.map_or_else(|| "--".to_owned(), |p| format!("{p}%"));
                ui.label(RichText::new(txt).small().monospace().strong().color(col));
            });
        });
        let desired = vec2(ui.available_width().max(80.0), 6.0);
        let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(3), BG_TERMINAL);
        if pct.is_some() && val > 0 {
            let fill_w = (rect.width() * (f32::from(val) / 100.0)).max(4.0);
            let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
            p.rect_filled(fill_rect, CornerRadius::same(3), col);
        }
    });
}

/// Monogram avatar circle used on Character cards and Favorites rows.
pub fn avatar_badge(ui: &mut Ui, initials: &str, accent: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same((size * 0.28) as u8),
        accent.linear_multiply(0.18),
        Stroke::new(1.0, accent.linear_multiply(0.65)),
        StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials,
        FontId::proportional(size * 0.38),
        accent,
    );
}

/// Original dusk waterfront. Coordinates are relative to the right bank so the
/// skyline stays behind the controls on small displays.
pub fn waterfront(ui: &Ui, r: Rect) {
    let p = ui.painter_at(r);
    let rgb = Color32::from_rgb;
    let ink = rgb(19, 18, 42);
    let horizon = r.bottom() - 26.;
    let right = r.right();
    let mut sky = egui::Mesh::default();
    for (y, c) in [
        (r.top(), rgb(57, 36, 110)),
        (r.top() + 58., rgb(198, 69, 142)),
        (horizon, rgb(255, 154, 91)),
        (r.bottom(), rgb(39, 29, 79)),
    ] {
        let n = sky.vertices.len() as u32;
        sky.colored_vertex(pos2(r.left(), y), c);
        sky.colored_vertex(pos2(right, y), c);
        if n > 0 {
            sky.add_triangle(n - 2, n - 1, n);
            sky.add_triangle(n, n - 1, n + 1);
        }
    }
    p.add(sky);
    let sun = pos2(right - 173., horizon - 54.);
    for i in [68, 60, 54] {
        p.circle_filled(sun, i as f32, Color32::from_white_alpha(14));
    }
    for i in -48..48 {
        if i > 0 && i % 7 < 2 {
            continue;
        }
        let w = (48_f32.powi(2) - (i as f32 + 0.5).powi(2)).sqrt();
        let y = sun.y + i as f32;
        p.rect_filled(
            Rect::from_min_max(pos2(sun.x - w, y), pos2(sun.x + w, y + 1.1)),
            0,
            rgb(255, (205 - i) as u8, 151),
        );
    }
    for layer in 0..2 {
        let mut x = right;
        for i in 0..32 {
            let w = (10 + (i * 29 + layer * 7) % 17) as f32;
            let h = (12 + (i * 37 + layer * 19) % 39) as f32 + if [4, 5, 13, 16].contains(&i) { 44. } else { 0. };
            let y = horizon - h + layer as f32 * 8.;
            let color = if layer == 0 { rgb(105, 46, 99) } else { ink };
            x -= w;
            p.rect_filled(Rect::from_min_max(pos2(x, y), pos2(x + w + 1., horizon)), 0, color);
            if h > 50. {
                p.line_segment([pos2(x + 5., y), pos2(x + 5., y - 12.)], Stroke::new(1.5, color));
                p.rect_filled(Rect::from_min_size(pos2(x + 2., y - 4.), vec2(w - 5., 6.)), 0, color);
            }
            if layer == 1 {
                for j in 0..((h - 12.) / 6.) as i32 {
                    if (i + j) % 3 == 0 {
                        continue;
                    }
                    let light = if i % 3 == 0 { rgb(122, 227, 233) } else { rgb(248, 131, 164) };
                    p.rect_filled(
                        Rect::from_min_size(pos2(x + 3., y + 5. + 6. * j as f32), vec2(w * 0.35, 1.3)),
                        0,
                        light,
                    );
                }
            }
        }
    }
    p.rect_filled(
        Rect::from_min_size(pos2(r.left(), horizon), vec2(r.width(), 26.)),
        0,
        rgb(45, 28, 76),
    );
    for i in 0..86 {
        let x = right - ((i * 73) % 488) as f32;
        let y = horizon + ((i * 29) % 25) as f32;
        p.line_segment(
            [pos2(x, y), pos2(x + 9. + (i % 18) as f32, y)],
            Stroke::new(1., Color32::from_rgba_unmultiplied(255, 146, 189, 110)),
        );
    }
    for (dx, s) in [(51., 1.), (97., 0.65), (381., 0.80)] {
        let top = pos2(right - dx, r.bottom() - 123. * s);
        p.line_segment([top, pos2(top.x + 12., r.bottom())], Stroke::new(5. * s, ink));
        for dir in [-1., 1.] {
            for (w, h) in [(22., -32.), (46., -14.), (43., 9.), (26., 30.)] {
                let mut prev = top;
                for k in 1..=12 {
                    let t = k as f32 / 12.;
                    let pt = top + vec2(w * t * dir, h * t - 52. * t * (1. - t)) * s;
                    p.line_segment([prev, pt], Stroke::new((7. - 6. * t) * s, ink));
                    p.line_segment([pt, pt + vec2(dir * 4., 10. * (1. - t)) * s], Stroke::new(1.6, ink));
                    prev = pt;
                }
            }
        }
    }
    let mut veil = egui::Mesh::default();
    for (x, a) in [(r.left(), 255), (r.left() + 240., 248), (right - 40., 0)] {
        let n = veil.vertices.len() as u32;
        for y in [r.top(), r.bottom()] {
            veil.colored_vertex(pos2(x, y), Color32::from_rgba_unmultiplied(24, 21, 50, a));
        }
        if n > 0 {
            veil.add_triangle(n - 2, n - 1, n);
            veil.add_triangle(n, n - 1, n + 1);
        }
    }
    p.add(veil);
}
