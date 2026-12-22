//! The editor's icons, drawn with the painter (the UI font has none of them).

use crate::theme;
use egui::{Color32, Painter, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2, pos2, vec2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    ToStart,
    Back,
    Play,
    Pause,
    Forward,
    ToEnd,
    Sound,
    Muted,
    /// A pair of scissors, 14 points wide.
    Scissors,
}

/// A square button with an icon; true when clicked.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, hint: &str) -> bool {
    let (rect, r) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let v = ui.style().interact(&r);
    let (fill, line, color) = (v.weak_bg_fill, v.bg_stroke, v.fg_stroke.color);
    ui.painter()
        .rect(rect.shrink(1.0), 6.0, fill, line, StrokeKind::Inside);
    draw(ui.painter(), icon, rect.center(), color);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, hint));
    crate::probe_ui!(ui, r, "ed:{icon:?}");
    super::tip_above(r, hint).clicked()
}

fn triangle(p: &Painter, tip: Pos2, base: f32, half: f32, color: Color32) {
    p.add(Shape::convex_polygon(
        vec![
            tip,
            pos2(tip.x + base, tip.y - half),
            pos2(tip.x + base, tip.y + half),
        ],
        color,
        Stroke::NONE,
    ));
}

fn bar(p: &Painter, c: Pos2, w: f32, h: f32, color: Color32) {
    p.rect_filled(Rect::from_center_size(c, vec2(w, h)), 0.5, color);
}

pub fn draw(p: &Painter, icon: Icon, c: Pos2, color: Color32) {
    match icon {
        Icon::Play => triangle(p, c + vec2(7.0, 0.0), -12.0, 7.0, color),
        Icon::Pause => {
            bar(p, c - vec2(3.5, 0.0), 3.5, 13.0, color);
            bar(p, c + vec2(3.5, 0.0), 3.5, 13.0, color);
        }
        Icon::Back => {
            triangle(p, c - vec2(5.0, 0.0), 7.0, 5.5, color);
            bar(p, c + vec2(5.0, 0.0), 2.0, 11.0, color);
        }
        Icon::Forward => {
            triangle(p, c + vec2(5.0, 0.0), -7.0, 5.5, color);
            bar(p, c - vec2(5.0, 0.0), 2.0, 11.0, color);
        }
        Icon::ToStart => {
            bar(p, c - vec2(7.0, 0.0), 2.0, 12.0, color);
            triangle(p, c - vec2(5.0, 0.0), 6.0, 5.5, color);
            triangle(p, c + vec2(1.0, 0.0), 6.0, 5.5, color);
        }
        Icon::ToEnd => {
            bar(p, c + vec2(7.0, 0.0), 2.0, 12.0, color);
            triangle(p, c + vec2(5.0, 0.0), -6.0, 5.5, color);
            triangle(p, c - vec2(1.0, 0.0), -6.0, 5.5, color);
        }
        Icon::Scissors => {
            let line = Stroke::new(1.4, color);
            for side in [-1.0, 1.0] {
                // A ring, and the blade that goes on from it across the other one.
                let ring = c + vec2(-4.5, 3.3 * side);
                p.circle_stroke(ring, 2.2, line);
                p.line_segment(
                    [ring + vec2(1.9, -1.2 * side), c + vec2(6.5, -3.9 * side)],
                    line,
                );
            }
        }
        Icon::Sound | Icon::Muted => {
            let c = c - vec2(3.0, 0.0);
            bar(p, c - vec2(4.0, 0.0), 4.0, 6.0, color);
            p.add(Shape::convex_polygon(
                vec![
                    c + vec2(-3.0, -3.0),
                    c + vec2(2.0, -7.0),
                    c + vec2(2.0, 7.0),
                    c + vec2(-3.0, 3.0),
                ],
                color,
                Stroke::NONE,
            ));
            if icon == Icon::Muted {
                let line = Stroke::new(1.6, theme::ERROR);
                p.line_segment([c + vec2(5.0, -3.5), c + vec2(12.0, 3.5)], line);
                p.line_segment([c + vec2(5.0, 3.5), c + vec2(12.0, -3.5)], line);
            } else {
                for r in [5.0f32, 8.5] {
                    let arc = (-4..=4)
                        .map(|i| {
                            let a = i as f32 * 0.2;
                            c + vec2(1.0 + r * a.cos(), r * a.sin())
                        })
                        .collect();
                    p.add(Shape::line(arc, Stroke::new(1.5, color)));
                }
            }
        }
    }
}
