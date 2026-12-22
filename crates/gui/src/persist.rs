//! settings.json for the GUI: the typed view of its free-form "ui" map, the window state,
//! and a background saver so the UI thread never waits for the disk (saves are atomic and
//! fsync'd by vidcomp-core, which can take tens of milliseconds).

use crate::editor::{Prefs, RECENT_FONTS, TIMELINE_STRIP};
use serde_json::{Map, Value, json};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use vidcomp_core::Config;

/// Keys of the "ui" map. Update preferences live in the same map.
pub mod keys {
    pub const PLAY_SOUND: &str = "play_sound";
    pub const OPEN_FOLDER: &str = "open_folder_when_done";
    /// The cut editor's preview volume (0 to 1), and whether it is muted.
    pub const PREVIEW_VOLUME: &str = "preview_volume";
    pub const PREVIEW_MUTED: &str = "preview_muted";
    /// Height of the editor's timeline (its thumbnail strip) in points.
    pub const TIMELINE: &str = "editor_timeline";
    /// Names of the fonts last used for texts, the latest first.
    pub const RECENT_FONTS: &str = "recent_fonts";
    pub const LAST_DIR: &str = "last_dir";
    pub const WINDOW: &str = "window";
    pub const SETTINGS_WIDTH: &str = "settings_width";
    /// Written by the 1.x app: `[queue width, settings width]`.
    pub const LEGACY_SPLITTER: &str = "splitter";
    /// Written by the 1.x app: `[x, y, width, height]` of the client area (logical).
    pub const LEGACY_GEOMETRY: &str = "geometry";
    /// `{check_on_startup, last_check, skipped_version}`, see [`super::UpdatePrefs`].
    pub const UPDATE: &str = "update";
}

/// The update checker's preferences (`ui.update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePrefs {
    pub check_on_startup: bool,
    /// Unix seconds of the last automatic or manual check, 0 = never.
    pub last_check: u64,
    /// Release tag the user chose to skip ("Skip this version"), empty = none.
    pub skipped_version: String,
}

impl Default for UpdatePrefs {
    fn default() -> Self {
        Self {
            check_on_startup: true,
            last_check: 0,
            skipped_version: String::new(),
        }
    }
}

/// The "ui" map with typed accessors; unknown keys are kept as they are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UiState {
    pub map: Map<String, Value>,
}

impl UiState {
    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.map
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    pub fn set_bool(&mut self, key: &str, v: bool) {
        self.map.insert(key.into(), Value::Bool(v));
    }

    pub fn str(&self, key: &str) -> &str {
        self.map.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn set_str(&mut self, key: &str, v: &str) {
        self.map.insert(key.into(), Value::String(v.into()));
    }

    pub fn play_sound(&self) -> bool {
        self.bool(keys::PLAY_SOUND, true)
    }

    pub fn open_folder_when_done(&self) -> bool {
        self.bool(keys::OPEN_FOLDER, false)
    }

    /// What the editor remembers; missing or mistyped values keep their defaults.
    pub fn editor(&self) -> Prefs {
        let number = |key: &str| self.map.get(key).and_then(Value::as_f64);
        let fonts = self.map.get(keys::RECENT_FONTS).and_then(Value::as_array);
        Prefs {
            volume: number(keys::PREVIEW_VOLUME)
                .filter(|v| (0.0..=1.0).contains(v))
                .map(|v| v as f32),
            muted: self.bool(keys::PREVIEW_MUTED, false),
            // The timeline itself keeps it within its limits.
            strip: number(keys::TIMELINE).map_or(TIMELINE_STRIP, |v| v as f32),
            recent_fonts: fonts
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(RECENT_FONTS)
                .map(str::to_owned)
                .collect(),
        }
    }

    pub fn set_editor(&mut self, p: &Prefs) {
        let hundredths = |v: f32| json!((f64::from(v) * 100.0).round() / 100.0);
        if let Some(v) = p.volume {
            self.map.insert(keys::PREVIEW_VOLUME.into(), hundredths(v));
        }
        self.set_bool(keys::PREVIEW_MUTED, p.muted);
        self.map.insert(keys::TIMELINE.into(), hundredths(p.strip));
        self.map
            .insert(keys::RECENT_FONTS.into(), json!(p.recent_fonts));
    }

    /// Width of the settings panel in points.
    pub fn settings_width(&self) -> Option<f32> {
        let w = self
            .map
            .get(keys::SETTINGS_WIDTH)
            .and_then(Value::as_f64)
            .or_else(|| {
                self.map
                    .get(keys::LEGACY_SPLITTER)
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_f64)
            })?;
        (w.is_finite() && w > 0.0).then_some(w as f32)
    }

    pub fn set_settings_width(&mut self, w: f32) {
        self.map.insert(
            keys::SETTINGS_WIDTH.into(),
            json!((f64::from(w) * 10.0).round() / 10.0),
        );
    }

    pub fn window(&self) -> Option<WindowState> {
        if let Some(w) = self.map.get(keys::WINDOW).and_then(WindowState::from_json) {
            return Some(w);
        }
        // The 1.x app saved Qt geometry; only its size is worth keeping.
        let g = self.map.get(keys::LEGACY_GEOMETRY)?.as_array()?;
        let num = |i: usize| g.get(i).and_then(Value::as_f64);
        Some(WindowState {
            position: None,
            width: num(2)? as f32,
            height: num(3)? as f32,
            maximized: false,
        })
        .filter(WindowState::is_sane)
    }

    pub fn set_window(&mut self, w: &WindowState) {
        self.map.insert(keys::WINDOW.into(), w.to_json());
    }

    /// The update preferences; missing or mistyped fields keep their defaults.
    pub fn update_prefs(&self) -> UpdatePrefs {
        let d = UpdatePrefs::default();
        let Some(o) = self.map.get(keys::UPDATE).and_then(Value::as_object) else {
            return d;
        };
        UpdatePrefs {
            check_on_startup: o
                .get("check_on_startup")
                .and_then(Value::as_bool)
                .unwrap_or(d.check_on_startup),
            // A float or negative number from a hand-edited file counts as "never checked".
            last_check: o
                .get("last_check")
                .and_then(Value::as_u64)
                .unwrap_or(d.last_check),
            skipped_version: o
                .get("skipped_version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }
    }

    pub fn set_update_prefs(&mut self, p: &UpdatePrefs) {
        self.map.insert(
            keys::UPDATE.into(),
            json!({
                "check_on_startup": p.check_on_startup,
                "last_check": p.last_check,
                "skipped_version": p.skipped_version,
            }),
        );
    }
}

/// Where the window was: outer top-left in physical pixels (so it means the same spot
/// whatever the monitor's scale), inner size in points, and whether it was maximized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowState {
    pub position: Option<(i32, i32)>,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl WindowState {
    fn is_sane(&self) -> bool {
        (200.0..20_000.0).contains(&self.width) && (150.0..20_000.0).contains(&self.height)
    }

    fn from_json(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        let num = |k: &str| o.get(k).and_then(Value::as_f64);
        let position = match (num("x"), num("y")) {
            (Some(x), Some(y)) if x.abs() < 1e6 && y.abs() < 1e6 => Some((x as i32, y as i32)),
            _ => None,
        };
        Some(WindowState {
            position,
            width: num("width")? as f32,
            height: num("height")? as f32,
            maximized: o.get("maximized").and_then(Value::as_bool).unwrap_or(false),
        })
        .filter(Self::is_sane)
    }

    fn to_json(self) -> Value {
        let mut m = Map::new();
        if let Some((x, y)) = self.position {
            m.insert("x".into(), json!(x));
            m.insert("y".into(), json!(y));
        }
        m.insert("width".into(), json!(self.width.round()));
        m.insert("height".into(), json!(self.height.round()));
        m.insert("maximized".into(), json!(self.maximized));
        Value::Object(m)
    }
}

enum Msg {
    Save(Box<Config>),
    /// Reply once everything sent before has been written.
    Flush(Sender<()>),
}

/// Writes settings.json on a background thread; a burst of saves becomes one write.
pub struct Saver {
    tx: Option<Sender<Msg>>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name("settings-saver".into())
            .spawn(move || save_loop(&rx))
        {
            Ok(thread) => Saver {
                tx: Some(tx),
                thread: Some(thread),
            },
            Err(e) => {
                log::error!("settings saver thread: {e}; saving on the UI thread");
                Saver {
                    tx: None,
                    thread: None,
                }
            }
        }
    }

    pub fn save(&self, config: Config) {
        match &self.tx {
            Some(tx) => {
                if let Err(mpsc::SendError(Msg::Save(c))) = tx.send(Msg::Save(Box::new(config))) {
                    write(&c);
                }
            }
            None => write(&config),
        }
    }

    /// Saves `config` and waits until it is on disk (at exit).
    pub fn save_and_wait(&mut self, config: Config) {
        self.save(config);
        if let Some(tx) = &self.tx {
            let (done_tx, done_rx) = mpsc::channel();
            if tx.send(Msg::Flush(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(5));
            }
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn save_loop(rx: &Receiver<Msg>) {
    while let Ok(first) = rx.recv() {
        let mut latest = None;
        let mut flushes = Vec::new();
        let mut take = |m: Msg| match m {
            Msg::Save(c) => latest = Some(c),
            Msg::Flush(reply) => flushes.push(reply),
        };
        take(first);
        while let Ok(m) = rx.try_recv() {
            take(m);
        }
        if let Some(c) = latest {
            write(&c);
        }
        for f in flushes {
            let _ = f.send(());
        }
    }
}

fn write(config: &Config) {
    let path = vidcomp_core::config_path();
    match config.save_to(&path) {
        Ok(()) => log::debug!("settings saved to {}", path.display()),
        Err(e) => log::warn!("could not save {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_round_trip_and_legacy() {
        let mut ui = UiState::default();
        assert_eq!(ui.window(), None);
        ui.map
            .insert(keys::LEGACY_GEOMETRY.into(), json!([10, 20, 1300, 800]));
        assert_eq!(
            ui.window(),
            Some(WindowState {
                position: None,
                width: 1300.0,
                height: 800.0,
                maximized: false
            })
        );
        let w = WindowState {
            position: Some((-2500, 60)),
            width: 1400.0,
            height: 820.0,
            maximized: true,
        };
        ui.set_window(&w);
        assert_eq!(ui.window(), Some(w));
        ui.map
            .insert(keys::WINDOW.into(), json!({"width": 5, "height": 5}));
        assert_eq!(
            ui.window().map(|w| w.width),
            Some(1300.0),
            "absurd sizes are ignored, the 1.x geometry is used instead"
        );
        ui.map.remove(keys::LEGACY_GEOMETRY);
        assert_eq!(ui.window(), None);
    }

    #[test]
    fn update_prefs_round_trip_and_defaults() {
        let mut ui = UiState::default();
        assert_eq!(ui.update_prefs(), UpdatePrefs::default());
        assert!(
            ui.update_prefs().check_on_startup,
            "checks are on by default"
        );
        let p = UpdatePrefs {
            check_on_startup: false,
            last_check: 1_796_934_840,
            skipped_version: "v2.1.0".into(),
        };
        ui.set_update_prefs(&p);
        assert_eq!(ui.update_prefs(), p);
        ui.map.insert(
            keys::UPDATE.into(),
            json!({"check_on_startup": "yes", "last_check": -5, "skipped_version": 3}),
        );
        assert_eq!(ui.update_prefs(), UpdatePrefs::default());
    }

    #[test]
    fn settings_width_prefers_new_key() {
        let mut ui = UiState::default();
        ui.map
            .insert(keys::LEGACY_SPLITTER.into(), json!([960, 440]));
        assert_eq!(ui.settings_width(), Some(440.0));
        ui.set_settings_width(512.34);
        assert_eq!(ui.settings_width(), Some(512.3));
        assert!(ui.play_sound());
        ui.set_bool(keys::PLAY_SOUND, false);
        assert!(!ui.play_sound());
    }

    #[test]
    fn editor_prefs_round_trip_and_defaults() {
        let mut ui = UiState::default();
        let d = Prefs {
            volume: None,
            muted: false,
            strip: TIMELINE_STRIP,
            recent_fonts: Vec::new(),
        };
        assert_eq!(ui.editor(), d);
        let p = Prefs {
            volume: Some(0.3),
            muted: true,
            strip: 141.0,
            recent_fonts: vec!["Impact".into(), "Arial".into()],
        };
        ui.set_editor(&p);
        assert_eq!(ui.editor(), p);
        // A hand-edited file never makes it louder than full.
        ui.map.insert(keys::PREVIEW_VOLUME.into(), json!(9));
        ui.map.insert(keys::TIMELINE.into(), json!("big"));
        ui.map.insert(
            keys::RECENT_FONTS.into(),
            json!([1, "a", "b", "c", "d", "e"]),
        );
        let e = ui.editor();
        assert_eq!((e.volume, e.strip), (None, TIMELINE_STRIP));
        assert_eq!(e.recent_fonts, ["a", "b", "c", "d"]);
    }
}
