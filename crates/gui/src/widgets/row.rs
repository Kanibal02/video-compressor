use egui::{Align, Layout, Rect, UiBuilder, Vec2};

/// A row with `lead` on the left and `group` at its right end, both laid out left to right.
///
/// egui moves keyboard focus (Tab) through widgets in the order they are added; a
/// right-to-left layout would add a right-aligned group backwards and Tab through it from
/// right to left. Here `group` is added in reading order instead, after `lead`, which gets
/// the room the group leaves (so a truncated label fills it, and anything wider is clipped).
/// The group's width and the row's height come from the previous pass; when they change,
/// the pass is discarded and redrawn with the new values.
///
/// The row takes exactly the width it is given, even in a pass that guessed wrong: a row
/// that grew would widen the `Ui` around it, and with it what comes below (a table would
/// keep the wider columns).
pub fn trailing_row<R>(
    ui: &mut egui::Ui,
    id_salt: &str,
    lead: impl FnOnce(&mut egui::Ui),
    group: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let id = ui.make_persistent_id(("trailing row", id_salt));
    let known = ui.data(|d| d.get_temp::<[f32; 2]>(id));
    let [group_w, row_h] = known.unwrap_or([0.0, ui.spacing().interact_size.y]);
    let width = ui.available_width();
    let start = ui.cursor().min;
    let row_rect = Rect::from_min_size(start, Vec2::new(width, row_h));
    let mut row = ui.new_child(
        UiBuilder::new()
            .id_salt(("trailing row", id_salt))
            .max_rect(row_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let spacing = row.spacing().item_spacing.x;
    let room = (width - group_w - spacing).max(0.0);
    // Not `allocate_*`: an interaction rect there would sit under the lead's widgets.
    let lead_rect = Rect::from_min_size(row.cursor().min, Vec2::new(room, row_h));
    let mut lead_ui = row.new_child(
        UiBuilder::new()
            .max_rect(lead_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    lead_ui.set_clip_rect(lead_rect.intersect(row.clip_rect()));
    lead(&mut lead_ui);
    row.advance_cursor_after_rect(lead_rect);
    let g = row.scope(group);
    let measured = [g.response.rect.width(), row.min_rect().height()];
    let changed =
        known.is_none_or(|k| (k[0] - measured[0]).abs() > 0.5 || (k[1] - measured[1]).abs() > 0.5);
    if changed {
        ui.data_mut(|d| d.insert_temp(id, measured));
        ui.ctx()
            .request_discard("a right-aligned group changed size");
    }
    ui.advance_cursor_after_rect(Rect::from_min_size(
        start,
        Vec2::new(width, row.min_rect().height()),
    ));
    g.inner
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `add` in a 400 x 300 point window until egui stops discarding passes.
    fn frame(ctx: &egui::Context, add: &mut dyn FnMut(&mut egui::Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(400.0, 300.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| add(ui));
        // Nothing is painted in this test.
        out.textures_delta.clear();
    }

    #[test]
    fn the_group_ends_at_the_right_edge_and_the_row_never_grows() {
        let ctx = egui::Context::default();
        let mut seen = Vec::new();
        for _ in 0..3 {
            frame(&ctx, &mut |ui| {
                let right = ui.max_rect().right();
                let width = ui.available_width();
                let (group, after) = (
                    trailing_row(
                        ui,
                        "test",
                        |ui| {
                            // Wider than the room it gets: must be clipped, not widen the row.
                            ui.allocate_exact_size(Vec2::new(1000.0, 20.0), egui::Sense::hover());
                        },
                        |ui| {
                            let a =
                                ui.allocate_exact_size(Vec2::new(40.0, 30.0), egui::Sense::hover());
                            let b =
                                ui.allocate_exact_size(Vec2::new(60.0, 30.0), egui::Sense::hover());
                            (a.0, b.0)
                        },
                    ),
                    ui.available_width(),
                );
                seen.push((group, right, width, after, ui.min_rect().width()));
            });
        }
        let ((a, b), right, width, after, used) = seen[seen.len() - 1];
        // Reading order left to right, the last one at the right edge.
        assert!(a.right() < b.left(), "{a:?} {b:?}");
        assert!((b.right() - right).abs() < 0.5, "{b:?} vs {right}");
        // The surrounding Ui kept its width.
        assert!(
            (after - width).abs() < 0.5 && used <= width + 0.5,
            "{after} {width} {used}"
        );
    }
}
