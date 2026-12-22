//! Fonts for texts on the video: the list of installed ones, their names drawn in themselves,
//! and loading the chosen one into egui. Reading fonts happens on a thread of its own.

use crate::theme;
use egui::epaint::text::{FontInsert, FontPriority, Fonts, InsertFontFamily, TextOptions};
use egui::{
    Align2, Color32, ColorImage, FontData, FontDefinitions, FontFamily, FontId, Key, Pos2, Rect,
    RichText, Sense, TextEdit, TextureHandle, TextureOptions, pos2, vec2,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Once, OnceLock};
use vidcomp_core::TextFont;

/// Listed first, as far as they are installed.
const COMMON: [&str; 8] = [
    "Segoe UI",
    "Arial",
    "Arial Black",
    "Impact",
    "Comic Sans MS",
    "Bahnschrift",
    "Georgia",
    "Consolas",
];
/// The font of a text without one of its own (what the export uses, too).
const DEFAULT: &str = "Segoe UI";
/// Fonts used before that are listed on top.
pub const RECENT: usize = 4;

const ROW: f32 = 28.0;
/// Size of the names in the list.
const SAMPLE: f32 = 16.0;

/// The installed fonts, once they are known.
static INSTALLED: OnceLock<Vec<TextFont>> = OnceLock::new();

/// Lists the fonts in the background, once per run of the app.
fn find_fonts(ctx: &egui::Context) {
    static START: Once = Once::new();
    let ctx = ctx.clone();
    START.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("font-list".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let fonts = vidcomp_shell::installed_fonts().unwrap_or_else(|e| {
                    log::warn!("no list of fonts: {e}");
                    Vec::new()
                });
                log::info!("{} fonts found in {:?}", fonts.len(), started.elapsed());
                let _ = INSTALLED.set(
                    fonts
                        .into_iter()
                        .map(|f| TextFont {
                            family: f.name,
                            regular: f.regular,
                            bold: f.bold,
                        })
                        .collect(),
                );
                ctx.request_repaint();
            });
        if let Err(e) = spawned {
            log::warn!("font list thread: {e}");
        }
    });
}

enum Ask {
    /// The whole font, to draw with.
    Load(PathBuf),
    /// Which characters a font has.
    Letters(PathBuf),
    /// A font's name drawn in itself.
    Sample {
        family: String,
        file: PathBuf,
        pixels_per_point: f32,
    },
}

enum Answer {
    Loaded(PathBuf, Option<FontData>),
    Letters(PathBuf, Option<HashSet<u32>>),
    Sample(String, Option<ColorImage>),
}

enum Sample {
    Waiting,
    Ready(TextureHandle),
    /// egui can't draw with it.
    Broken,
}

/// The fonts as one editor uses them. Dropping it ends its thread.
pub struct TextFonts {
    ask: Option<Sender<Ask>>,
    answers: Receiver<Answer>,
    samples: HashMap<String, Sample>,
    /// Files being read, or (`false`) that can't be used.
    files: HashMap<PathBuf, bool>,
    /// The characters the fonts have, `None` while not known.
    letters: HashMap<PathBuf, Option<HashSet<u32>>>,
    /// Names of the fonts last chosen, the latest first.
    recent: Vec<String>,
    search: String,
}

impl TextFonts {
    pub fn new(ctx: &egui::Context, recent: Vec<String>) -> Self {
        find_fonts(ctx);
        let (ask, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("fonts".into())
            .spawn(move || work(&ctx, &asked, &answer));
        if let Err(e) = &spawned {
            log::warn!("font thread: {e}");
        }
        Self {
            ask: spawned.is_ok().then_some(ask),
            answers,
            samples: HashMap::new(),
            files: HashMap::new(),
            letters: HashMap::new(),
            recent,
            search: String::new(),
        }
    }

    /// Names of the fonts last chosen, to be remembered.
    pub fn recent(&self) -> &[String] {
        &self.recent
    }

    fn ask(&self, a: Ask) {
        if let Some(tx) = &self.ask {
            let _ = tx.send(a);
        }
    }

    /// Takes what the thread has read. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(a) = self.answers.try_recv() {
            match a {
                Answer::Loaded(path, Some(data)) => {
                    let name = egui_name(&path);
                    // Active from the next pass on.
                    ctx.add_font(FontInsert {
                        name: name.clone(),
                        data,
                        families: vec![InsertFontFamily {
                            family: FontFamily::Name(name.into()),
                            priority: FontPriority::Highest,
                        }],
                    });
                    ctx.request_repaint();
                }
                Answer::Loaded(path, None) => {
                    log::warn!("a font of the video can't be read, drawing Segoe UI instead");
                    self.files.insert(path, false);
                }
                Answer::Letters(path, letters) => {
                    self.letters.insert(path, letters);
                }
                Answer::Sample(family, image) => {
                    let s = match image {
                        Some(i) => Sample::Ready(ctx.load_texture(
                            "font sample",
                            i,
                            TextureOptions::LINEAR,
                        )),
                        None => Sample::Broken,
                    };
                    self.samples.insert(family, s);
                }
            }
        }
    }

    /// The egui family to draw a text with; Segoe UI as long as its font isn't loaded.
    pub fn family(
        &mut self,
        ctx: &egui::Context,
        font: Option<&TextFont>,
        bold: bool,
    ) -> FontFamily {
        let standard = if bold {
            FontFamily::Name(theme::BOLD.into())
        } else {
            FontFamily::Proportional
        };
        let Some(font) = font else { return standard };
        let path = match &font.bold {
            Some(b) if bold => b,
            _ => &font.regular,
        };
        let family = FontFamily::Name(egui_name(path).into());
        if ctx.fonts(|f| f.definitions().families.contains_key(&family)) {
            return family;
        }
        if !self.files.contains_key(path) {
            self.files.insert(path.clone(), true);
            self.ask(Ask::Load(path.clone()));
        }
        standard
    }

    /// The characters of `text` its font doesn't have. The preview borrows them from other
    /// fonts, but ffmpeg can't, and draws empty boxes.
    pub fn lacking(&mut self, font: Option<&TextFont>, bold: bool, text: &str) -> String {
        if text.is_ascii() {
            return String::new();
        }
        let path = match font {
            Some(TextFont { bold: Some(b), .. }) if bold => b.clone(),
            Some(f) => f.regular.clone(),
            None => {
                let dir = std::env::var_os("SystemRoot").map(PathBuf::from);
                let file = if bold { "segoeuib.ttf" } else { "segoeui.ttf" };
                dir.unwrap_or_default().join("Fonts").join(file)
            }
        };
        match self.letters.get(&path) {
            Some(Some(has)) => not_in(has, text),
            Some(None) => String::new(),
            None => {
                self.letters.insert(path.clone(), None);
                self.ask(Ask::Letters(path));
                String::new()
            }
        }
    }

    fn sample(&mut self, ui: &egui::Ui, font: &TextFont) -> &Sample {
        if !self.samples.contains_key(&font.family) {
            self.samples.insert(font.family.clone(), Sample::Waiting);
            self.ask(Ask::Sample {
                family: font.family.clone(),
                file: font.regular.clone(),
                pixels_per_point: ui.ctx().pixels_per_point(),
            });
        }
        self.samples.get(&font.family).unwrap_or(&Sample::Waiting)
    }

    /// Draws a font's name in the font itself, or plainly until that is ready.
    fn draw_name(&mut self, ui: &egui::Ui, rect: Rect, font: &TextFont, color: Color32) {
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        if let Sample::Ready(tex) = self.sample(ui, font) {
            let ppp = ui.ctx().pixels_per_point();
            let mut size = tex.resolution_vec2() / ppp;
            // Some fonts reach far above and below their line, or have very wide letters.
            size *= (rect.height() / size.y).min(rect.width() / size.x).min(1.0);
            let snap = |v: f32| (v * ppp).round() / ppp;
            let at = pos2(snap(rect.left()), snap(rect.center().y - size.y / 2.0));
            let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
            painter.image(tex.id(), Rect::from_min_size(at, size), uv, color);
        } else {
            painter.text(
                rect.left_center(),
                Align2::LEFT_CENTER,
                &font.family,
                FontId::proportional(theme::BODY),
                color,
            );
        }
    }

    /// The button with the current font, which opens the list. True when it changed.
    pub fn picker(&mut self, ui: &mut egui::Ui, current: &mut Option<TextFont>) -> bool {
        let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
        crate::probe_ui!(ui, r, "ed_font");
        let v = *ui.style().interact(&r);
        ui.painter().rect(
            rect,
            6.0,
            v.weak_bg_fill,
            v.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let standard = TextFont {
            family: DEFAULT.into(),
            regular: PathBuf::new(),
            bold: None,
        };
        let shown = current.as_ref().unwrap_or(&standard);
        let room = Rect::from_min_max(rect.min + vec2(10.0, 3.0), rect.max - vec2(28.0, 3.0));
        if current.is_some() {
            self.draw_name(ui, room, shown, theme::TEXT_BRIGHT);
        } else {
            ui.painter().text(
                room.left_center(),
                Align2::LEFT_CENTER,
                DEFAULT,
                FontId::proportional(SAMPLE),
                theme::TEXT_BRIGHT,
            );
        }
        let c = pos2(rect.right() - 15.0, rect.center().y);
        ui.painter().line(
            vec![
                c + vec2(-4.0, -2.0),
                c + vec2(0.0, 2.5),
                c + vec2(4.0, -2.0),
            ],
            egui::Stroke::new(1.5, theme::MUTED),
        );
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Font"));
        let opened = r.clicked();
        if opened {
            self.search.clear();
        }
        let popup = egui::Popup::from_toggle_button_response(&r)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(rect.width())
            .show(|ui| {
                let picked = self.list(ui, opened, shown);
                if picked.is_some() {
                    ui.close();
                }
                picked
            });
        let Some(font) = popup.and_then(|p| p.inner) else {
            return false;
        };
        self.recent.retain(|n| *n != font.family);
        self.recent.insert(0, font.family.clone());
        self.recent.truncate(RECENT);
        *current = (font.family != DEFAULT).then_some(font);
        true
    }

    fn list(&mut self, ui: &mut egui::Ui, opened: bool, current: &TextFont) -> Option<TextFont> {
        let field = ui.add(
            TextEdit::singleline(&mut self.search)
                .id_salt("font search")
                .hint_text("Search fonts")
                .desired_width(f32::INFINITY),
        );
        crate::probe_ui!(ui, field, "ed_font_search");
        if opened {
            field.request_focus();
        }
        let Some(all) = INSTALLED.get() else {
            ui.label(RichText::new("Looking for the fonts...").color(theme::MUTED));
            return None;
        };
        let usable = |f: &TextFont| !matches!(self.samples.get(&f.family), Some(Sample::Broken));
        let fonts: Vec<&TextFont> = all.iter().filter(|f| usable(f)).collect();
        let names: Vec<&str> = fonts.iter().map(|f| f.family.as_str()).collect();
        let lines = lines(&names, &self.search, &self.recent);
        let mut picked = None;
        // Enter takes the first one found.
        if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            picked = lines.iter().find_map(|l| match l {
                Line::Font(i) => fonts.get(*i).copied().cloned(),
                Line::Title(_) => None,
            });
        }
        if lines.is_empty() {
            ui.label(RichText::new("No font with that name").color(theme::MUTED));
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .max_height(300.0)
            .auto_shrink([false, true])
            .show_rows(ui, ROW, lines.len(), |ui, range| {
                for (n, line) in range.clone().zip(&lines[range]) {
                    let size = vec2(ui.available_width(), ROW);
                    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
                    let i = match line {
                        Line::Title(t) => {
                            ui.painter().text(
                                rect.left_bottom() + vec2(4.0, -4.0),
                                Align2::LEFT_BOTTOM,
                                t,
                                FontId::proportional(theme::SMALL),
                                theme::ACCENT_TEXT,
                            );
                            continue;
                        }
                        Line::Font(i) => *i,
                    };
                    let Some(font) = fonts.get(i) else { continue };
                    if n < 12 {
                        crate::probe_ui!(ui, r, "ed_font:{}", font.family);
                    }
                    let on = font.family == current.family;
                    if on || r.hovered() {
                        let fill = if on { theme::SELECTION } else { theme::HOVER };
                        ui.painter().rect_filled(rect, 5.0, fill);
                    }
                    self.draw_name(ui, rect.shrink2(vec2(8.0, 3.0)), font, theme::TEXT);
                    // Not every font draws its own name legibly.
                    if r.on_hover_text(&font.family).clicked() {
                        picked = Some((*font).clone());
                    }
                }
            });
        picked
    }
}

/// A line of the list: a heading, or a font by its index.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Line {
    Title(&'static str),
    Font(usize),
}

/// The list's lines: what matches the search, or all fonts with the recent and the common ones
/// on top.
fn lines(names: &[&str], search: &str, recent: &[String]) -> Vec<Line> {
    let search = search.trim().to_lowercase();
    if !search.is_empty() {
        let mut hits: Vec<(bool, usize)> = names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| n.to_lowercase().find(&search).map(|at| (at > 0, i)))
            .collect();
        // Names that begin with it first, otherwise in order.
        hits.sort_unstable();
        return hits.into_iter().map(|(_, i)| Line::Font(i)).collect();
    }
    let find = |n: &str| names.iter().position(|x| *x == n);
    let mut out = Vec::new();
    let mut section = |title, fonts: Vec<usize>| {
        if !fonts.is_empty() {
            out.push(Line::Title(title));
            out.extend(fonts.into_iter().map(Line::Font));
        }
    };
    section("Recent", recent.iter().filter_map(|n| find(n)).collect());
    let common = COMMON.iter().filter(|c| !recent.iter().any(|r| r == *c));
    section("Common", common.filter_map(|n| find(n)).collect());
    section("All fonts", (0..names.len()).collect());
    out
}

/// The characters of `text` that aren't in `has`, each once.
fn not_in(has: &HashSet<u32>, text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        // Joiners and the like can't be seen themselves.
        let hidden =
            c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{fe00}'..='\u{fe0f}');
        if !c.is_ascii() && !hidden && !has.contains(&u32::from(c)) && !out.contains(c) {
            out.push(c);
        }
    }
    out
}

fn letters(file: &Path) -> Option<HashSet<u32>> {
    use skrifa::MetadataProvider as _;
    let bytes = std::fs::read(file).ok()?;
    let font = skrifa::FontRef::from_index(&bytes, 0).ok()?;
    Some(font.charmap().mappings().map(|m| m.0).collect())
}

fn egui_name(path: &Path) -> String {
    format!("file:{}", path.display())
}

fn work(ctx: &egui::Context, asked: &Receiver<Ask>, answer: &Sender<Answer>) {
    while let Ok(a) = asked.recv() {
        let a = match a {
            Ask::Load(path) => {
                // Drawn once first: egui leaves a font it can't read out, and then has
                // nothing to draw the text with.
                let data = std::fs::read(&path).ok().map(FontData::from_owned);
                let data = data.filter(|d| draw(d.clone(), "Abc", 1.0).is_some());
                Answer::Loaded(path, data)
            }
            Ask::Letters(path) => {
                let has = letters(&path);
                Answer::Letters(path, has)
            }
            Ask::Sample {
                family,
                file,
                pixels_per_point,
            } => {
                let image = std::fs::read(&file)
                    .ok()
                    .and_then(|b| draw(FontData::from_owned(b), &family, pixels_per_point));
                Answer::Sample(family, image)
            }
        };
        if answer.send(a).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// `text` in white on nothing, cropped to what is drawn. With an egui font set of its own, so
/// the app's isn't rebuilt for every line of the list.
fn draw(font: FontData, text: &str, pixels_per_point: f32) -> Option<ColorImage> {
    // egui panics on a font it can't parse, so that is found out first. The guard around the
    // drawing is for damaged files that only look like fonts.
    skrifa::FontRef::from_index(font.bytes(), font.index).ok()?;
    let text = text.to_owned();
    let work = move || draw_checked(font, text, pixels_per_point);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).ok()?
}

fn draw_checked(font: FontData, text: String, pixels_per_point: f32) -> Option<ColorImage> {
    let mut defs = FontDefinitions::empty();
    defs.font_data.insert("font".into(), font.into());
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        defs.families.insert(family, vec!["font".into()]);
    }
    let mut fonts = Fonts::new(TextOptions::default(), defs);
    let galley = fonts
        .with_pixels_per_point(pixels_per_point)
        .layout_no_wrap(text, FontId::proportional(SAMPLE), Color32::WHITE);
    let atlas = fonts.image();
    // Where each glyph is in the atlas, and where it goes, in pixels.
    let mut glyphs = Vec::new();
    for row in &galley.rows {
        for g in row.glyphs.iter().filter(|g| !g.uv_rect.is_nothing()) {
            let at = (row.pos + g.pos.to_vec2() + g.uv_rect.offset) * pixels_per_point;
            glyphs.push((g.uv_rect, at.x.round() as i32, at.y.round() as i32));
        }
    }
    let size = |a: u16, b: u16| i32::from(b) - i32::from(a);
    let left = glyphs.iter().map(|g| g.1).min()?;
    let top = glyphs.iter().map(|g| g.2).min()?;
    let right = glyphs
        .iter()
        .map(|g| g.1 + size(g.0.min[0], g.0.max[0]))
        .max()?;
    let bottom = glyphs
        .iter()
        .map(|g| g.2 + size(g.0.min[1], g.0.max[1]))
        .max()?;
    let (w, h) = ((right - left) as usize, (bottom - top) as usize);
    if w == 0 || h == 0 || w > 4096 || h > 1024 {
        return None;
    }
    let mut out = ColorImage::filled([w, h], Color32::TRANSPARENT);
    let mut ink = false;
    for (uv, x, y) in glyphs {
        for (row, v) in (uv.min[1]..uv.max[1]).enumerate() {
            for (col, u) in (uv.min[0]..uv.max[0]).enumerate() {
                let from = atlas[(usize::from(u), usize::from(v))];
                let to = &mut out[((x - left) as usize + col, (y - top) as usize + row)];
                // Neighbouring letters may overlap.
                if from.a() > to.a() {
                    *to = Color32::from_white_alpha(from.a());
                    ink = true;
                }
            }
        }
    }
    ink.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_recent_and_common_fonts_on_top() {
        let names = ["Arial", "Georgia", "Impact", "Other", "Segoe UI"];
        let recent = ["Other".to_owned(), "Impact".into(), "Gone".into()];
        assert_eq!(
            lines(&names, " ", &recent)[..8],
            [
                Line::Title("Recent"),
                Line::Font(3),
                Line::Font(2),
                Line::Title("Common"),
                Line::Font(4),
                Line::Font(0),
                Line::Font(1),
                Line::Title("All fonts"),
            ]
        );
        // Beginning with it before containing it.
        assert_eq!(lines(&names, "O", &recent)[0], Line::Font(3));
        assert_eq!(lines(&names, "o", &recent).len(), 3);
        assert_eq!(lines(&names, "zzz", &recent), []);
        assert_eq!(lines(&names, "", &[])[0], Line::Title("Common"));
    }

    #[test]
    fn something_that_is_no_font_is_not_drawn() {
        assert!(draw(FontData::from_owned(vec![1, 2, 3]), "Abc", 1.0).is_none());
        assert!(draw(FontData::from_owned(Vec::new()), "Abc", 1.0).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn letters_a_font_lacks_are_found() {
        let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap();
        let has = letters(&dir.join("Fonts").join("segoeui.ttf")).unwrap();
        assert_eq!(not_in(&has, "Zażółć Ж € a\nb\u{fe0f}"), "");
        assert_eq!(
            not_in(&has, "\u{1F600} hi \u{1F600}\u{4F60}"),
            "\u{1F600}\u{4F60}"
        );
        assert!(letters(&dir.join("Fonts").join("nothere.ttf")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_name_is_drawn_in_its_font() {
        let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap();
        let font =
            |f: &str| FontData::from_owned(std::fs::read(dir.join("Fonts").join(f)).unwrap());
        let a = draw(font("arial.ttf"), "Hamburg", 1.0).unwrap();
        let b = draw(font("arialbd.ttf"), "Hamburg", 1.0).unwrap();
        assert!(
            a.width() > 40 && (10..24).contains(&a.height()),
            "{:?}",
            a.resolution()
        );
        assert_ne!(a, b);
    }
}
