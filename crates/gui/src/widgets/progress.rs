use crate::theme;
use egui::{Color32, FontId, Sense, Vec2};

/// Room kept free on each side of the text inside the pill.
const TEXT_PAD: f32 = 5.0;

/// The progress column: a rounded track, a fill for `fraction` (if any) in `color`, and a
/// status text centred on top: the first of `texts` (longest first) that fits the pill, else
/// the last one. Returns the cell's response and whether the first text had to be replaced
/// (the caller then shows it as a tooltip).
pub fn progress_cell(
    ui: &mut egui::Ui,
    fraction: Option<f32>,
    color: Color32,
    texts: &[&str],
) -> (egui::Response, bool) {
    let w = ui.available_width().max(40.0);
    let h = (ui.available_height() - 10.0).clamp(14.0, 22.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return (response, false);
    }
    let radius = 6.0;
    let painter = ui.painter();
    painter.rect_filled(rect, radius, theme::PROGRESS_TRACK);
    if let Some(f) = fraction.filter(|f| *f > 0.0) {
        let mut fill = rect;
        // Never thinner than the rounding, so the start of the bar stays a pill.
        fill.set_width((rect.width() * f.min(1.0)).max(radius * 2.0));
        painter.rect_filled(fill, radius, color);
    }
    let font = FontId::proportional(theme::SMALL);
    let room = rect.width() - 2.0 * TEXT_PAD;
    let mut shortened = false;
    let mut chosen = None;
    for (i, t) in texts.iter().enumerate() {
        let galley = painter.layout_no_wrap((*t).to_owned(), font.clone(), theme::TEXT_BRIGHT);
        let last = i + 1 == texts.len();
        if galley.size().x <= room || last {
            shortened = i > 0;
            chosen = Some(galley);
            break;
        }
    }
    if let Some(galley) = chosen {
        let pos = rect.center() - galley.size() / 2.0;
        // Clipped to the pill if even the shortest text is too wide (a very narrow column).
        painter
            .with_clip_rect(rect.intersect(painter.clip_rect()))
            .galley(pos, galley, theme::TEXT_BRIGHT);
    }
    (response, shortened)
}

/// The overall progress bar under the table.
pub fn thin_bar(ui: &mut egui::Ui, fraction: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 6.0), Sense::hover());
    bar(ui, rect, fraction);
}

/// A slim accent bar filled to `fraction` in `rect`.
pub fn bar(ui: &egui::Ui, rect: egui::Rect, fraction: f32) {
    let radius = rect.height() / 2.0;
    ui.painter()
        .rect_filled(rect, radius, theme::PROGRESS_TRACK);
    if fraction > 0.0 {
        let mut f = rect;
        f.set_width(rect.width() * fraction.min(1.0));
        ui.painter().rect_filled(f, radius, theme::ACCENT);
    }
}
