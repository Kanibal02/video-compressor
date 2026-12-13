//! The settings.json file: user settings, free-form UI state owned by the GUI, and the
//! learned rate-control calibration.
//!
//! Shape: `{"version": N, "settings": {...}, "ui": {...}, "calibration": {...}}`.
//! Location: `$VIDCOMP_CONFIG_DIR` if set; else the exe's folder when a settings.json is
//! already there (portable use); else `%APPDATA%/Video Compressor`, the folder the Python
//! 1.0 app used, so upgrades keep their settings.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::calibration::{self, Calibration};
use crate::settings::{Multipass, Settings};

/// Folder name under %APPDATA%.
pub const APP_NAME: &str = "Video Compressor";
/// Version written to settings.json. Files older than this are migrated on load.
pub const CONFIG_VERSION: u32 = 5;
const FILE_NAME: &str = "settings.json";

/// Directory holding settings.json (see the module docs for the lookup order).
pub fn config_dir() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    resolve_config_dir(
        std::env::var_os("VIDCOMP_CONFIG_DIR"),
        exe_dir.as_deref(),
        std::env::var_os("APPDATA"),
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")),
    )
}

fn non_empty(v: Option<OsString>) -> Option<OsString> {
    v.filter(|s| !s.is_empty())
}

fn resolve_config_dir(
    env_dir: Option<OsString>,
    exe_dir: Option<&Path>,
    appdata: Option<OsString>,
    xdg_config: Option<OsString>,
    home: Option<OsString>,
) -> PathBuf {
    if let Some(dir) = non_empty(env_dir) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = exe_dir.filter(|d| d.join(FILE_NAME).is_file()) {
        return dir.to_path_buf();
    }
    if let Some(appdata) = non_empty(appdata) {
        return PathBuf::from(appdata).join(APP_NAME);
    }
    if let Some(xdg) = non_empty(xdg_config) {
        return PathBuf::from(xdg).join(APP_NAME);
    }
    match non_empty(home) {
        Some(home) => PathBuf::from(home).join(".config").join(APP_NAME),
        None => PathBuf::from(APP_NAME),
    }
}

/// Full path of settings.json.
pub fn config_path() -> PathBuf {
    config_dir().join(FILE_NAME)
}

/// Contents of settings.json.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub settings: Settings,
    /// GUI state (window geometry, splitter sizes, ...); kept verbatim.
    pub ui: Map<String, Value>,
    /// Saved calibration values only (apply with [`Calibration::with_saved`] or
    /// [`Calibration::merge`]).
    pub calibration: BTreeMap<String, f64>,
}

impl Config {
    /// Loads settings.json from [`config_path`]. A missing or unreadable file gives defaults.
    pub fn load() -> Config {
        Self::load_from(&config_path())
    }

    /// Like [`Config::load`] for an explicit file.
    pub fn load_from(path: &Path) -> Config {
        read_settled(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|v| Self::from_json(&v))
            .unwrap_or_default()
    }

    /// Interprets a parsed settings.json, applying the migrations for older versions.
    pub fn from_json(data: &Value) -> Config {
        let Some(obj) = data.as_object() else {
            return Config::default();
        };
        let mut settings = Settings::from_json(obj.get("settings").unwrap_or(&Value::Null));
        let version = obj.get("version").and_then(Value::as_f64).unwrap_or(1.0);
        if version < 2.0 && settings.speed == 5 {
            settings.speed = 4; // old default; p5 turned out slower with no quality gain
        }
        if version < 3.0 {
            // old defaults that benchmarks showed cost speed for no quality
            if settings.lookahead == 20 {
                settings.lookahead = 0;
            }
            if settings.multipass == Multipass::Qres {
                settings.multipass = Multipass::Disabled;
            }
        }
        if version < 4.0 && settings.encoder == "h264_nvenc" {
            settings.encoder = "hevc_nvenc".into(); // new default
        }
        if version < 5.0 {
            // Old defaults, superseded by measurement with the version 5 rate control:
            // single-pass non-turbo NVENC landed 0.93-1.0x of the request, qres 0.996-1.006x;
            // the size model made 3% more margin than needed.
            if settings.multipass == Multipass::Disabled {
                settings.multipass = Multipass::Qres;
            }
            if settings.safety_margin == 3.0 {
                settings.safety_margin = 2.0;
            }
        }
        // Version 5 changed the NVENC rate-control arguments (-maxrate 1.5x -> 1x), so
        // factors learned before describe an encoder that no longer exists (the 1.0 app's
        // had often drifted to 1.4, which put every file ~25% under its target).
        let calibration = if version < 5.0 {
            BTreeMap::new()
        } else {
            obj.get("calibration")
                .map(calibration::parse_json)
                .unwrap_or_default()
        };
        Config {
            settings,
            ui: obj
                .get("ui")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            calibration,
        }
    }

    /// The settings.json document for this config, at [`CONFIG_VERSION`].
    pub fn to_json(&self) -> Value {
        json!({
            "version": CONFIG_VERSION,
            "settings": self.settings.to_json(),
            "ui": self.ui,
            "calibration": self.calibration,
        })
    }

    /// Saves to [`config_path`] atomically, creating the folder.
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_path())
    }

    /// Like [`Config::save`] for an explicit file.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &self.to_json())
    }
}

/// Writes a uniquely named temp file next to `path` and renames it over `path`, so a crash
/// never leaves a half-written settings file and concurrent savers (the GUI and a CLI run)
/// never write into each other's temp file.
fn write_atomic(path: &Path, value: &Value) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(value).map_err(io::Error::other)?;
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = TempFile(PathBuf::from(tmp_name));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp.0)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    // std's rename replaces the target even while others have it open for reading (POSIX
    // semantics on current Windows); it can still be refused for a moment, see
    // BUSY_RETRIES.
    for delay in BUSY_RETRIES {
        match std::fs::rename(&tmp.0, path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => std::thread::sleep(delay),
            other => return other,
        }
    }
    std::fs::rename(&tmp.0, path)
}

/// Removes the temp file if the save fails anywhere (a no-op after the rename).
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Waits between attempts when Windows reports settings.json as busy: replacing it fails
/// while another process has it open without delete sharing (an antivirus scan, an
/// editor), and opening it fails for a moment while another save replaces it. Both clear
/// within milliseconds.
const BUSY_RETRIES: [Duration; 8] = [
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
    Duration::from_millis(320),
    Duration::from_millis(640),
];

/// `fs::read`, retried while the file is busy (see [`BUSY_RETRIES`]). Without this a load
/// that coincided with another program's save fell back to the defaults.
fn read_settled(path: &Path) -> io::Result<Vec<u8>> {
    for delay in BUSY_RETRIES {
        match std::fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => std::thread::sleep(delay),
            other => return other,
        }
    }
    std::fs::read(path)
}

/// Stores the calibration in [`config_path`] without touching anything else in the file
/// (read-modify-write; used by the CLI, which doesn't own the GUI's settings).
pub fn save_calibration(calib: &Calibration) -> io::Result<()> {
    save_calibration_to(&config_path(), calib)
}

/// Like [`save_calibration`] for an explicit file. A file older than [`CONFIG_VERSION`]
/// is brought up to date on the way (settings migrated as [`Config::from_json`] does; the
/// `ui` state and unknown top-level keys are kept).
///
/// A file that exists but can't be read or isn't a JSON object is left alone and an
/// `InvalidData` (or the read) error is returned: rewriting it would throw away the user's
/// settings over, say, one stray comma from hand-editing. Python replaced such a file.
pub fn save_calibration_to(path: &Path, calib: &Calibration) -> io::Result<()> {
    let mut doc = match read_settled(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is not a settings object; left unchanged",
                        path.display()
                    ),
                ));
            }
            Err(e) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is not valid JSON ({e}); left unchanged", path.display()),
                ));
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Map::from_iter([("version".to_string(), json!(CONFIG_VERSION))])
        }
        Err(e) => return Err(e),
    };
    // An older file gets its settings migrated now (exactly what the next load would do):
    // keeping the old version would make that load drop the calibration saved here as
    // pre-version-5 data.
    let version = doc.get("version").and_then(Value::as_f64).unwrap_or(1.0);
    if version < f64::from(CONFIG_VERSION) {
        let migrated = Config::from_json(&Value::Object(doc.clone()));
        doc.insert("settings".into(), migrated.settings.to_json());
        doc.insert("version".into(), json!(CONFIG_VERSION));
    }
    doc.insert("calibration".into(), json!(calib.snapshot()));
    write_atomic(path, &Value::Object(doc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_resolution_order() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_dir = tmp.path().join("exe");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            resolve_config_dir(os("X:/env"), Some(&exe_dir), os("A:/appdata"), None, None),
            PathBuf::from("X:/env")
        );
        assert_eq!(
            resolve_config_dir(os(""), Some(&exe_dir), os("A:/appdata"), None, None),
            Path::new("A:/appdata").join(APP_NAME)
        );
        std::fs::write(exe_dir.join(FILE_NAME), "{}").unwrap();
        assert_eq!(
            resolve_config_dir(None, Some(&exe_dir), os("A:/appdata"), None, None),
            exe_dir
        );
        assert_eq!(
            resolve_config_dir(None, None, None, None, os("/home/u")),
            Path::new("/home/u").join(".config").join(APP_NAME)
        );
    }

    #[test]
    fn migrations() {
        let v1 = json!({"settings": {"speed": 5, "lookahead": 20, "multipass": "qres", "encoder": "h264_nvenc"}});
        let c = Config::from_json(&v1);
        assert_eq!((c.settings.speed, c.settings.lookahead), (4, 0));
        // qres -> disabled (version 3's default) -> qres (version 5's).
        assert_eq!(c.settings.multipass, Multipass::Qres);
        assert_eq!(c.settings.encoder, "hevc_nvenc");

        let v3 = json!({"version": 3, "settings": {"speed": 5, "lookahead": 20, "encoder": "h264_nvenc"}});
        let c = Config::from_json(&v3);
        assert_eq!((c.settings.speed, c.settings.lookahead), (5, 20));
        assert_eq!(c.settings.encoder, "hevc_nvenc");

        // The 1.0 app's last format: learned calibration is dropped (old NVENC arguments).
        let v4 = json!({"version": 4, "settings": {"encoder": "h264_nvenc"}, "ui": {"geometry": [1, 2, 3, 4]},
                        "calibration": {"hevc_nvenc|vbr": 1.4, "hevc_nvenc|vbr|turbo": 1.4}});
        let c = Config::from_json(&v4);
        assert_eq!(c.settings.encoder, "h264_nvenc");
        assert_eq!(c.ui["geometry"], json!([1, 2, 3, 4]));
        assert!(c.calibration.is_empty());

        // Version 4: the old defaults "disabled" and 3.0 become the new ones; anything else
        // the user chose stays.
        let c = Config::from_json(
            &json!({"version": 4, "settings": {"multipass": "disabled", "safety_margin": 3.0}}),
        );
        assert_eq!(
            (c.settings.multipass, c.settings.safety_margin),
            (Multipass::Qres, 2.0)
        );
        let c = Config::from_json(
            &json!({"version": 4, "settings": {"multipass": "fullres", "safety_margin": 5}}),
        );
        assert_eq!(
            (c.settings.multipass, c.settings.safety_margin),
            (Multipass::Fullres, 5.0)
        );
        let c = Config::from_json(
            &json!({"version": 5, "settings": {"multipass": "disabled", "safety_margin": 3.0}}),
        );
        assert_eq!(
            (c.settings.multipass, c.settings.safety_margin),
            (Multipass::Disabled, 3.0),
            "a current file keeps what the user chose"
        );

        let v5 = json!({"version": 5, "settings": {"encoder": "h264_nvenc"},
                        "calibration": {"hevc_nvenc|vbr": 1.1, "bad": "x"}});
        let c = Config::from_json(&v5);
        assert_eq!(
            c.calibration,
            BTreeMap::from([("hevc_nvenc|vbr".to_string(), 1.1)])
        );
        assert_eq!(Config::from_json(&json!([1])), Config::default());
    }

    #[test]
    fn save_load_round_trip_and_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join(FILE_NAME);
        assert_eq!(Config::load_from(&path), Config::default());

        let mut c = Config::default();
        c.settings.cq = 31;
        c.ui.insert("splitter".into(), json!([300, 500]));
        c.calibration.insert("av1_nvenc|vbr".into(), 1.1);
        c.save_to(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 5"));
        assert_eq!(Config::load_from(&path), c);

        let calib = Calibration::new();
        calib.merge([("x|vbr".to_string(), 1.2)]);
        save_calibration_to(&path, &calib).unwrap();
        let reloaded = Config::load_from(&path);
        assert_eq!(reloaded.settings.cq, 31);
        assert_eq!(reloaded.ui["splitter"], json!([300, 500]));
        assert_eq!(reloaded.calibration["x|vbr"], 1.2);
        assert!(
            !reloaded.calibration.contains_key("hevc_nvenc|vbr"),
            "no seeds"
        );

        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(Config::load_from(&path), Config::default());
        assert!(
            std::fs::read_dir(tmp.path().join("nested"))
                .unwrap()
                .all(|e| e.unwrap().file_name() == FILE_NAME),
            "no temp files left behind"
        );
        let fresh = tmp.path().join("fresh.json");
        save_calibration_to(&fresh, &calib).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&fresh).unwrap()).unwrap();
        assert_eq!(v["version"], json!(CONFIG_VERSION));
    }

    /// The CLI saving into the 1.0 app's file must not lose what it learned on the next
    /// load, nor anything the GUI owns.
    #[test]
    fn calibration_save_upgrades_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        let old = json!({"version": 4, "settings": {"cq": 31, "lookahead": 20, "encoder": "h264_nvenc"},
                         "ui": {"geometry": [1, 2, 3, 4]}, "calibration": {"hevc_nvenc|vbr": 1.4},
                         "extra": true});
        std::fs::write(&path, old.to_string()).unwrap();
        let before = Config::load_from(&path);
        let calib = Calibration::with_saved(&before.calibration);
        assert_eq!(calib.get("hevc_nvenc|vbr"), 1.0);
        calib.merge([("hevc_nvenc|vbr".to_string(), 1.02)]);
        save_calibration_to(&path, &calib).unwrap();
        let after = Config::load_from(&path);
        assert_eq!(after.settings, before.settings);
        assert_eq!(after.ui, before.ui);
        assert_eq!(after.calibration["hevc_nvenc|vbr"], 1.02);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            (v["version"].clone(), v["extra"].clone()),
            (json!(CONFIG_VERSION), json!(true))
        );
    }

    /// A hand-edited file with a syntax error must survive a CLI run untouched.
    #[test]
    fn calibration_save_leaves_broken_files_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        let calib = Calibration::new();
        for text in [
            r#"{"version": 5, "settings": {"cq": 31, "output_dir": "D:/out",}, "ui": {"geometry": [1,2,3,4]}}"#,
            "[1, 2]",
        ] {
            std::fs::write(&path, text).unwrap();
            let err = save_calibration_to(&path, &calib).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    /// Concurrent savers used to share one `settings.json.tmp` and fail or publish a
    /// half-written file; now every save succeeds and readers only see whole documents.
    #[test]
    fn concurrent_saves_and_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(FILE_NAME);
        let mut c = Config::default();
        for i in 0..200 {
            c.ui.insert(
                format!("key{i}"),
                json!([i, "some text to make the file bigger"]),
            );
        }
        c.save_to(&path).unwrap();
        let calib = Calibration::new();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (errors, bad_reads) = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut bad = 0;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    // A reader can be refused while a rename is in progress; what it must
                    // never see is a partial document.
                    if let Ok(bytes) = std::fs::read(&path)
                        && serde_json::from_slice::<Value>(&bytes).is_err()
                    {
                        bad += 1;
                    }
                }
                bad
            });
            let writers: Vec<_> = (0..4)
                .map(|w| {
                    let (c, calib, path) = (&c, &calib, &path);
                    scope.spawn(move || {
                        (0..50)
                            .filter_map(|i| {
                                let r = if (w + i) % 2 == 0 {
                                    c.save_to(path)
                                } else {
                                    save_calibration_to(path, calib)
                                };
                                r.err().map(|e| format!("{:?}: {e}", e.kind()))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let errors: Vec<String> = writers
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect();
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            (errors, reader.join().unwrap())
        });
        assert_eq!((errors, bad_reads), (Vec::<String>::new(), 0));
        let loaded = Config::load_from(&path);
        assert_eq!(loaded.ui.len(), 200);
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "no temp files left behind"
        );
    }
}
