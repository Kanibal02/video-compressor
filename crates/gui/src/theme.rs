//! Colours, fonts and egui style: the dark look of the prototype the user picked (accent
//! #6d5cff on #16171d / #1b1c23, larger text, roomy rows).

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, Vec2};
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(0x16, 0x17, 0x1d);
pub const PANEL: Color32 = Color32::from_rgb(0x1b, 0x1c, 0x23);
pub const STRIPE: Color32 = Color32::from_rgb(0x1f, 0x20, 0x28);
pub const FIELD: Color32 = Color32::from_rgb(0x23, 0x24, 0x2d);
pub const HOVER: Color32 = Color32::from_rgb(0x2b, 0x2c, 0x37);
pub const BORDER: Color32 = Color32::from_rgb(0x2c, 0x2d, 0x38);
pub const ACCENT: Color32 = Color32::from_rgb(0x6d, 0x5c, 0xff);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x7f, 0x70, 0xff);
pub const ACCENT_DISABLED: Color32 = Color32::from_rgb(0x3b, 0x35, 0x70);
pub const ACCENT_DISABLED_TEXT: Color32 = Color32::from_rgb(0x9d, 0x98, 0xc8);
/// Frame of an unticked check box: 3.4:1 against the cards' background (1.x's #454859 is
/// only 1.9:1 there; non-text controls need 3:1).
pub const CHECK_BORDER: Color32 = Color32::from_rgb(0x68, 0x6b, 0x7d);
/// Selected table rows (1.x: #2d2a55): dark enough that coloured and muted text stay
/// readable on it. Only the table uses it; text selection in fields keeps the brighter
/// accent tint, which a dark fill would hide.
pub const SELECTION: Color32 = Color32::from_rgb(0x2d, 0x2a, 0x55);
/// Muted text on a selected row (MUTED is too dark there).
pub const MUTED_SELECTED: Color32 = Color32::from_rgb(0xa9, 0xaa, 0xb8);
pub const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe6, 0xee);
pub const TEXT_BRIGHT: Color32 = Color32::from_rgb(0xf1, 0xf1, 0xf6);
pub const MUTED: Color32 = Color32::from_rgb(0x8a, 0x8b, 0x99);
pub const FAINT: Color32 = Color32::from_rgb(0x5d, 0x60, 0x70);
/// Default colour of the plan and result cells.
pub const CELL: Color32 = Color32::from_rgb(0xc9, 0xca, 0xd6);
pub const PROGRESS_TRACK: Color32 = Color32::from_rgb(0x26, 0x28, 0x33);
pub const DONE: Color32 = Color32::from_rgb(0x2f, 0x9e, 0x5b);
pub const FAILED: Color32 = Color32::from_rgb(0xb3, 0x3a, 0x3a);
pub const WARN: Color32 = Color32::from_rgb(0xfb, 0x92, 0x3c);
pub const ERROR: Color32 = Color32::from_rgb(0xf8, 0x71, 0x71);
pub const TURBO: Color32 = Color32::from_rgb(0xfa, 0xcc, 0x15);
pub const TURBO_BG: Color32 = Color32::from_rgb(0x3a, 0x32, 0x17);
/// The update banner above the queue: a dark accent tint.
pub const BANNER: Color32 = Color32::from_rgb(0x23, 0x21, 0x42);
/// Text in the success / accent colours, brighter than the fills for contrast on dark.
pub const DONE_TEXT: Color32 = Color32::from_rgb(0x4a, 0xde, 0x80);
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(0x9d, 0x92, 0xff);

/// Text sizes in points.
pub const BODY: f32 = 13.5;
pub const SMALL: f32 = 11.5;
pub const TITLE: f32 = 17.0;

/// Colour of the plan cell by predicted quality (same table as the 1.x app).
pub fn quality_color(quality: &str) -> Color32 {
    match quality {
        "Excellent" => Color32::from_rgb(0x4a, 0xde, 0x80),
        "Good" => Color32::from_rgb(0xa3, 0xe6, 0x35),
        "OK" => Color32::from_rgb(0xfa, 0xcc, 0x15),
        "Low" => Color32::from_rgb(0xfb, 0x92, 0x3c),
        "Very low" => Color32::from_rgb(0xf8, 0x71, 0x71),
        "CQ" => Color32::from_rgb(0x93, 0xc5, 0xfd),
        _ => CELL,
    }
}

/// Font files tried in order for the UI text; Segoe UI is on every Windows 10/11.
const UI_FONTS: [&str; 3] = ["segoeui.ttf", "tahoma.ttf", "arial.ttf"];
/// Symbols the UI itself uses (⚡ ⚠) that Segoe UI lacks; loaded up front so the first use
/// doesn't wait for the system font scan.
const SYMBOL_FONTS: [&str; 1] = ["seguisym.ttf"];
const MONO_FONTS: [&str; 2] = ["consola.ttf", "cour.ttf"];
/// The family of bold text put on a video in the editor (the UI itself doesn't use it).
pub const BOLD: &str = "bold";
const BOLD_FONTS: [&str; 3] = ["segoeuib.ttf", "tahomabd.ttf", "arialbd.ttf"];

fn fonts_dir() -> std::path::PathBuf {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    std::path::PathBuf::from(windir).join("Fonts")
}

fn load_first(names: &[&str]) -> Option<(String, Vec<u8>)> {
    let dir = fonts_dir();
    names.iter().find_map(|n| {
        let bytes = std::fs::read(dir.join(n)).ok()?;
        Some(((*n).to_owned(), bytes))
    })
}

/// Loads the system fonts. Returns false if no usable UI font was found (egui's bundled
/// fonts are not compiled in, so the caller must not show any text then).
pub fn install_fonts(ctx: &egui::Context) -> bool {
    let mut defs = FontDefinitions::empty();
    let mut add = |family: FontFamily, names: &[&str]| -> bool {
        match load_first(names) {
            Some((name, bytes)) => {
                defs.font_data
                    .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
                defs.families.entry(family).or_default().push(name);
                true
            }
            None => false,
        }
    };
    if !add(FontFamily::Proportional, &UI_FONTS) {
        log::error!("no UI font found in {}", fonts_dir().display());
        return false;
    }
    add(FontFamily::Proportional, &SYMBOL_FONTS);
    let have_mono = add(FontFamily::Monospace, &MONO_FONTS);
    add(FontFamily::Monospace, &SYMBOL_FONTS);
    if !have_mono {
        // Monospace must exist; the UI font does the job.
        let ui_font = defs
            .families
            .get(&FontFamily::Proportional)
            .and_then(|f| f.first().cloned());
        if let Some(name) = ui_font {
            defs.families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, name);
        }
    }
    add_bold(&mut defs);
    ctx.set_fonts(defs);
    true
}

/// The bold family: egui panics on a family that isn't there, so without the font it falls
/// back to the normal one.
fn add_bold(defs: &mut FontDefinitions) {
    let mut names = Vec::new();
    if let Some((name, bytes)) = load_first(&BOLD_FONTS) {
        defs.font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        names.push(name);
    }
    if let Some(normal) = defs.families.get(&FontFamily::Proportional) {
        names.extend(normal.iter().cloned());
    }
    defs.families.insert(FontFamily::Name(BOLD.into()), names);
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    // Dark title bar whatever the Windows theme; both hosts apply viewport commands.
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        use egui::TextStyle as T;
        style
            .text_styles
            .insert(T::Body, FontId::proportional(BODY));
        style
            .text_styles
            .insert(T::Button, FontId::proportional(BODY));
        style
            .text_styles
            .insert(T::Small, FontId::proportional(SMALL));
        style
            .text_styles
            .insert(T::Heading, FontId::proportional(TITLE));
        style
            .text_styles
            .insert(T::Monospace, FontId::monospace(BODY));
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style.spacing.interact_size.y = 26.0;
        style.spacing.combo_height = 300.0;
        style.interaction.tooltip_delay = 0.4;
        let v = &mut style.visuals;
        v.dark_mode = true;
        // Hinting on and no sub-pixel binning: the crispest egui can draw text at 100%.
        v.text_options.font_hinting = true;
        v.text_options.subpixel_binning = false;
        v.override_text_color = None;
        v.panel_fill = PANEL;
        v.window_fill = PANEL;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = FIELD;
        v.text_edit_bg_color = Some(FIELD);
        v.faint_bg_color = STRIPE;
        v.selection.bg_fill = ACCENT.gamma_multiply(0.55);
        v.selection.stroke = Stroke::new(1.0, TEXT);
        v.hyperlink_color = ACCENT;
        v.warn_fg_color = WARN;
        v.error_fg_color = ERROR;
        let r = CornerRadius::same(6);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.corner_radius = r;
        for w in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = r;
            w.fg_stroke = Stroke::new(1.0, TEXT);
        }
        v.widgets.inactive.bg_fill = FIELD;
        v.widgets.inactive.weak_bg_fill = FIELD;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.hovered.bg_fill = HOVER;
        v.widgets.hovered.weak_bg_fill = HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.gamma_multiply(0.7));
        v.widgets.active.bg_fill = ACCENT;
        v.widgets.active.weak_bg_fill = ACCENT.gamma_multiply(0.8);
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.open.weak_bg_fill = HOVER;
        v.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT);
    });
}
