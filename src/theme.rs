//! Suisho visual language, taken from the Figma file.
//!
//! The design is a near-black stage (`#0A0F17`) lit by white at different
//! opacities, Inter for every glyph, and a single cool gradient reserved for
//! the app mark. Everything here is expressed in Figma pixels; the app scales
//! the 1440×900 canvas to the window.

use egui::{
    epaint::PathStroke, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// The Now Playing frame background.
pub const BG: Color32 = Color32::from_rgb(0x0A, 0x0F, 0x17);
pub const WHITE: Color32 = Color32::WHITE;
pub const TRAFFIC_RED: Color32 = Color32::from_rgb(0xFF, 0x5E, 0x57);
pub const TRAFFIC_YELLOW: Color32 = Color32::from_rgb(0xFF, 0xBD, 0x2E);
pub const TRAFFIC_GREEN: Color32 = Color32::from_rgb(0x29, 0xC7, 0x40);
pub const DANGER: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x63);

/// Opaque backing for small text that sits over the blurred artwork.
///
/// A translucent card lets a bright cover through and drops 11 px labels below
/// AA contrast. Panels that carry secondary copy use this instead.
pub const PANEL: Color32 = Color32::from_rgb(0x0E, 0x14, 0x1E);

/// White with a 0–1 opacity.
pub fn white(a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * a.clamp(0.0, 1.0)) as u8)
}

pub fn black(a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(0, 0, 0, (255.0 * a.clamp(0.0, 1.0)) as u8)
}

// ---------------------------------------------------------------------------
// Type — Inter only, per the design
// ---------------------------------------------------------------------------

const INTER: &[u8] = include_bytes!("../assets/fonts/Inter-400.ttf");
const INTER_MED: &[u8] = include_bytes!("../assets/fonts/Inter-500.ttf");
const INTER_SEMI: &[u8] = include_bytes!("../assets/fonts/Inter-600.ttf");
const INTER_BOLD: &[u8] = include_bytes!("../assets/fonts/Inter-700.ttf");

#[derive(Clone, Copy)]
pub enum Weight {
    Regular,
    Medium,
    Semi,
    Bold,
}

/// Install Inter and the dark, transparent style the app paints over.
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let faces: [(&str, &[u8]); 4] = [
        ("Inter", INTER),
        ("Inter Medium", INTER_MED),
        ("Inter Semi", INTER_SEMI),
        ("Inter Bold", INTER_BOLD),
    ];

    let fallbacks: Vec<String> = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    for (name, bytes) in faces {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
        let mut list = vec![name.to_owned()];
        list.extend(fallbacks.iter().cloned());
        fonts.families.insert(FontFamily::Name(name.into()), list);
    }

    // Any generic widget text is Inter too.
    let mut proportional = vec!["Inter".to_owned()];
    proportional.extend(fallbacks);
    fonts
        .families
        .insert(FontFamily::Proportional, proportional);

    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(WHITE);
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = Color32::from_rgb(0x11, 0x17, 0x21);
    v.window_stroke = Stroke::new(1.0, white(0.12));
    v.extreme_bg_color = Color32::from_rgb(0x10, 0x16, 0x20);
    v.faint_bg_color = white(0.04);
    v.selection.bg_fill = white(0.22);
    v.selection.stroke = Stroke::new(1.0, WHITE);
    v.widgets.noninteractive.bg_fill = white(0.05);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, white(0.10));
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, white(0.70));
    v.widgets.inactive.bg_fill = white(0.08);
    v.widgets.inactive.weak_bg_fill = white(0.06);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, white(0.80));
    v.widgets.hovered.bg_fill = white(0.16);
    v.widgets.hovered.weak_bg_fill = white(0.12);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, WHITE);
    v.widgets.active.bg_fill = white(0.24);
    v.widgets.active.weak_bg_fill = white(0.20);
    v.widgets.active.fg_stroke = Stroke::new(1.0, WHITE);
    v.window_corner_radius = CornerRadius::same(18);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, v.clone());
    ctx.set_visuals_of(egui::Theme::Light, v);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.window_margin = egui::Margin::same(20);
        style.spacing.button_padding = Vec2::new(14.0, 8.0);
    });
}

pub fn font(size: f32, weight: Weight) -> FontId {
    let family = match weight {
        Weight::Regular => "Inter",
        Weight::Medium => "Inter Medium",
        Weight::Semi => "Inter Semi",
        Weight::Bold => "Inter Bold",
    };
    FontId::new(size, FontFamily::Name(family.into()))
}

// ---------------------------------------------------------------------------
// Paint helpers
// ---------------------------------------------------------------------------

/// Vertical gradient fill.
pub fn vgrad(painter: &Painter, rect: Rect, top: Color32, bottom: Color32) {
    if !rect.is_positive() {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(Shape::mesh(mesh));
}

pub fn outline(painter: &Painter, rect: Rect, radius: f32, color: Color32, width: f32) {
    painter.rect_stroke(
        rect,
        CornerRadius::same(radius as u8),
        Stroke::new(width, color),
        StrokeKind::Inside,
    );
}

/// A liquid-glass panel: translucent dark backing with a soft top sheen and a
/// rim highlight. The backing stays dark enough to keep text readable over the
/// blurred artwork.
pub fn liquid_glass(painter: &Painter, rect: Rect, radius: f32) {
    if !rect.is_positive() {
        return;
    }
    let r = CornerRadius::same(radius as u8);
    // Dark translucent base so the backdrop bleeds through but copy stays legible.
    painter.rect_filled(
        rect,
        r,
        Color32::from_rgba_unmultiplied(0x12, 0x18, 0x22, 0x96),
    );
    // Glass body: a faint white tint over the whole surface.
    painter.rect_filled(
        rect,
        r,
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x08),
    );
    // Top sheen band to suggest curved glass.
    let sheen = Rect::from_min_max(
        rect.left_top(),
        Pos2::new(rect.right(), rect.top() + rect.height() * 0.38),
    );
    painter.rect_filled(
        sheen,
        CornerRadius {
            nw: r.nw,
            ne: r.ne,
            sw: 0,
            se: 0,
        },
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 0x07),
    );
    // Rim: soft border plus a brighter top catch.
    outline(painter, rect, radius, white(0.18), 1.0);
    let top = rect.shrink2(Vec2::new(radius.max(10.0), 0.0));
    line(
        painter,
        Pos2::new(top.left(), rect.top() + 1.0),
        Pos2::new(top.right(), rect.top() + 1.0),
        white(0.34),
        1.0,
    );
}

/// Soft drop shadow for the cover: stacked rounded rectangles fading out.
pub fn drop_shadow(painter: &Painter, rect: Rect, radius: f32, blur: f32, dy: f32, alpha: f32) {
    let steps = 12;
    for i in (0..steps).rev() {
        let t = i as f32 / steps as f32;
        let grow = blur * (1.0 - t) * 0.9;
        let r = rect.translate(Vec2::new(0.0, dy * t)).expand(grow);
        let a = alpha * 0.10 * (1.0 - t).powf(1.4);
        painter.rect_filled(
            r,
            CornerRadius::same((radius + grow).max(0.0) as u8),
            black(a),
        );
    }
}

pub fn line(painter: &Painter, a: Pos2, b: Pos2, color: Color32, width: f32) {
    painter.line_segment([a, b], Stroke::new(width, color));
}

pub fn truncate(painter: &Painter, text: &str, font: FontId, max_w: f32) -> String {
    let galley = painter.layout_no_wrap(text.to_owned(), font.clone(), WHITE);
    if galley.rect.width() <= max_w {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let trial = format!("{out}{ch}…");
        let g = painter.layout_no_wrap(trial.clone(), font.clone(), WHITE);
        if g.rect.width() > max_w {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Icons — drawn on a 24×24 grid, stroke width in design pixels
// ---------------------------------------------------------------------------

#[allow(dead_code)] // the full set is part of the design system
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Play,
    Pause,
    Prev,
    Next,
    Star,
    StarFilled,
    Shuffle,
    Repeat,
    VolumeLow,
    VolumeHigh,
    Close,
    Search,
    Sliders,
    Dots,
    Lyrics,
    Note,
    Check,
    Ext,
    Minimize,
    Maximize,
}

pub fn icon(painter: &Painter, rect: Rect, kind: Icon, color: Color32, width: f32) {
    let s = rect.width().min(rect.height()) / 24.0;
    let c = rect.center();
    let p = |x: f32, y: f32| Pos2::new(c.x + (x - 12.0) * s, c.y + (y - 12.0) * s);
    let stroke = Stroke::new((width * s).max(0.8), color);

    match kind {
        Icon::Play => {
            painter.add(Shape::convex_polygon(
                vec![p(8.5, 5.5), p(19.0, 12.0), p(8.5, 18.5)],
                color,
                PathStroke::NONE,
            ));
        }
        Icon::Pause => {
            for x in [5.0f32, 14.0] {
                painter.rect_filled(
                    Rect::from_min_max(p(x, 5.0), p(x + 5.0, 19.0)),
                    CornerRadius::same((s * 0.6) as u8),
                    color,
                );
            }
        }
        Icon::Prev | Icon::Next => {
            let dir: f32 = if kind == Icon::Prev { 1.0 } else { -1.0 };
            // bar on the side the triangle points away from
            let x0 = 12.0 - 6.0 * dir;
            let x1 = 12.0 - 4.4 * dir;
            painter.rect_filled(
                Rect::from_min_max(p(x0.min(x1), 6.0), p(x0.max(x1), 18.0)),
                CornerRadius::same((s * 0.4) as u8),
                color,
            );
            painter.add(Shape::convex_polygon(
                vec![
                    p(12.0 - 5.0 * dir, 6.0),
                    p(12.0 - 5.0 * dir, 18.0),
                    p(12.0 + 6.0 * dir, 12.0),
                ],
                color,
                PathStroke::NONE,
            ));
        }
        Icon::Star | Icon::StarFilled => {
            let pts = star_points(p(12.0, 12.2), 7.6 * s, 3.5 * s, 5);
            if kind == Icon::StarFilled {
                painter.add(Shape::convex_polygon(pts, color, PathStroke::NONE));
            } else {
                painter.add(Shape::closed_line(pts, stroke));
            }
        }
        Icon::Shuffle => {
            // Two ribbons crossing. Upper ribbon leaves right, lower enters
            // from the left and leaves right, the middle is the crossing.
            painter.add(Shape::line(
                vec![p(4.0, 7.0), p(8.0, 7.0), p(16.0, 17.0), p(20.0, 17.0)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![p(4.0, 17.0), p(8.0, 17.0), p(12.0, 12.5)],
                stroke,
            ));
            painter.add(Shape::line(
                vec![p(12.6, 11.2), p(16.0, 7.0), p(20.0, 7.0)],
                stroke,
            ));
            arrow_head(painter, p(20.0, 7.0), p(16.4, 7.0), s, color);
            arrow_head(painter, p(20.0, 17.0), p(16.4, 17.0), s, color);
        }
        Icon::Repeat => {
            painter.rect_stroke(
                Rect::from_min_max(p(4.5, 6.5), p(19.5, 17.5)),
                CornerRadius::same((3.0 * s) as u8),
                stroke,
                StrokeKind::Middle,
            );
            // arrow returning into the top edge
            arrow_head(painter, p(16.0, 6.5), p(16.0, 10.5), s, color);
        }
        Icon::VolumeLow | Icon::VolumeHigh => {
            painter.add(Shape::closed_line(
                vec![
                    p(3.5, 9.0),
                    p(6.5, 9.0),
                    p(10.5, 5.5),
                    p(10.5, 18.5),
                    p(6.5, 15.0),
                    p(3.5, 15.0),
                ],
                stroke,
            ));
            painter.add(Shape::line(
                vec![
                    p(13.5, 9.0),
                    p(15.0, 10.6),
                    p(15.6, 12.0),
                    p(15.0, 13.4),
                    p(13.5, 15.0),
                ],
                stroke,
            ));
            if kind == Icon::VolumeHigh {
                painter.add(Shape::line(
                    vec![
                        p(17.5, 7.2),
                        p(19.2, 9.2),
                        p(19.8, 12.0),
                        p(19.2, 14.8),
                        p(17.5, 16.8),
                    ],
                    stroke,
                ));
            }
        }
        Icon::Close => {
            line(painter, p(8.0, 8.0), p(16.0, 16.0), color, stroke.width);
            line(painter, p(16.0, 8.0), p(8.0, 16.0), color, stroke.width);
        }
        Icon::Search => {
            painter.circle_stroke(p(10.5, 10.5), 6.0 * s, stroke);
            line(painter, p(15.0, 15.0), p(19.5, 19.5), color, stroke.width);
        }
        Icon::Sliders => {
            for (y, kx) in [(7.0f32, 15.0f32), (12.0, 8.0), (17.0, 13.0)] {
                line(painter, p(4.0, y), p(20.0, y), color, stroke.width * 0.85);
                painter.circle_filled(p(kx, y), 2.1 * s, color);
            }
        }
        Icon::Dots => {
            for x in [7.0f32, 12.0, 17.0] {
                painter.circle_filled(p(x, 12.0), 1.5 * s, color);
            }
        }
        Icon::Lyrics => {
            // speech bubble with two text rules
            let r = Rect::from_min_max(p(4.5, 4.5), p(19.5, 16.5));
            painter.rect_stroke(
                r,
                CornerRadius::same((4.0 * s) as u8),
                stroke,
                StrokeKind::Middle,
            );
            painter.add(Shape::line(
                vec![p(8.0, 16.5), p(8.0, 20.0), p(11.6, 16.5)],
                stroke,
            ));
            line(
                painter,
                p(8.0, 8.5),
                p(16.0, 8.5),
                color,
                stroke.width * 0.9,
            );
            line(
                painter,
                p(8.0, 12.0),
                p(13.0, 12.0),
                color,
                stroke.width * 0.9,
            );
        }
        Icon::Note => {
            line(painter, p(14.5, 4.5), p(14.5, 16.0), color, stroke.width);
            line(painter, p(14.5, 5.0), p(19.0, 6.2), color, stroke.width);
            line(painter, p(14.5, 8.2), p(19.0, 9.4), color, stroke.width);
            painter.circle_filled(p(11.8, 16.8), 3.2 * s, color);
        }
        Icon::Check => {
            line(painter, p(5.0, 12.5), p(10.0, 17.0), color, stroke.width);
            line(painter, p(10.0, 17.0), p(19.0, 7.0), color, stroke.width);
        }
        Icon::Ext => {
            painter.rect_stroke(
                Rect::from_min_max(p(4.0, 8.0), p(16.0, 20.0)),
                CornerRadius::same((2.0 * s) as u8),
                stroke,
                StrokeKind::Middle,
            );
            line(painter, p(10.0, 14.0), p(20.0, 4.0), color, stroke.width);
            painter.add(Shape::line(
                vec![p(14.0, 4.0), p(20.0, 4.0), p(20.0, 10.0)],
                stroke,
            ));
        }
        Icon::Minimize => {
            line(painter, p(7.0, 12.0), p(17.0, 12.0), color, stroke.width);
        }
        Icon::Maximize => {
            painter.rect_stroke(
                Rect::from_min_max(p(7.0, 7.0), p(17.0, 17.0)),
                CornerRadius::same((1.5 * s) as u8),
                stroke,
                StrokeKind::Middle,
            );
        }
    }
}

fn star_points(center: Pos2, outer: f32, inner: f32, points: usize) -> Vec<Pos2> {
    let mut out = Vec::with_capacity(points * 2);
    for i in 0..points * 2 {
        let r = if i % 2 == 0 { outer } else { inner };
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / points as f32;
        out.push(Pos2::new(center.x + r * a.cos(), center.y + r * a.sin()));
    }
    out
}

fn arrow_head(painter: &Painter, tip: Pos2, from: Pos2, s: f32, color: Color32) {
    let dir = (tip - from).normalized();
    let n = Vec2::new(-dir.y, dir.x);
    let back = tip - dir * (4.2 * s);
    painter.add(Shape::convex_polygon(
        vec![tip, back + n * (2.5 * s), back - n * (2.5 * s)],
        color,
        PathStroke::NONE,
    ));
}

/// A circular focus ring for a keyboard-focused control, drawn just outside it.
pub fn focus_ring(painter: &Painter, rect: Rect, radius: f32) {
    painter.rect_stroke(
        rect.expand(2.0),
        CornerRadius::same((radius + 2.0) as u8),
        Stroke::new(2.0, white(0.88)),
        StrokeKind::Outside,
    );
}

/// A circular icon button in the design's white-on-glass style.
///
/// `label` names the control for screen readers and tooltips; every icon
/// button carries one so the interface is not silent.
#[allow(clippy::too_many_arguments)]
pub fn glass_button(
    ui: &mut egui::Ui,
    rect: Rect,
    kind: Icon,
    label: &str,
    icon_size: f32,
    fill_alpha: f32,
    hover_alpha: f32,
    active: bool,
    id: impl std::hash::Hash + std::fmt::Debug,
) -> egui::Response {
    let resp = ui
        .interact(rect, egui::Id::unique(id), egui::Sense::click())
        .on_hover_text(label);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), active, label)
    });
    let hovered = resp.hovered();
    let a = if active {
        fill_alpha.max(0.26)
    } else if hovered {
        hover_alpha
    } else {
        fill_alpha
    };
    if a > 0.0 {
        ui.painter()
            .circle_filled(rect.center(), rect.width() * 0.5, white(a));
    }
    let color = if resp.is_pointer_button_down_on() {
        white(0.75)
    } else {
        WHITE
    };
    icon(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(icon_size)),
        kind,
        color,
        2.0,
    );
    if resp.has_focus() {
        focus_ring(ui.painter(), rect, rect.width() * 0.5);
    }
    resp
}
