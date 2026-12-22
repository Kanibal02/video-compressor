//! The self-test's side inside the app: conditions, commands and checks that need the
//! app's state. A child module of `app`, so it can read the app's private fields.

use super::App;
use crate::backend::Backend;
use crate::selftest::{Cmd, Cond, probed};
use serde_json::Value;
use std::path::PathBuf;
use vidcomp_core::ENCODERS;
use vidcomp_queue::JobStatus;

impl App {
    pub(super) fn selftest_step(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Some(mut st) = self.selftest.take() else {
            return;
        };
        let rows = &self.rows;
        let running = self.running;
        let encoders_known = self.encoders.is_some();
        let update_checking = self.updates.checking();
        let update_stage = self.updates.stage_name();
        let cond = |c: Cond| match c {
            Cond::UpdateIdle => !update_checking,
            Cond::UpdateStage(s) => update_stage == s,
            Cond::AllReady => {
                !rows.is_empty()
                    && rows
                        .iter()
                        .all(|j| j.status == JobStatus::Ready && !j.probing_complexity)
            }
            Cond::AnyEncoding => rows.iter().any(|j| j.status == JobStatus::Encoding),
            Cond::LongStage => rows
                .iter()
                .any(|j| j.status == JobStatus::Encoding && j.stage.contains("retry")),
            Cond::Running => running,
            Cond::NotRunning => !running,
            Cond::EncodersKnown => encoders_known,
            Cond::AllAnalysed => {
                !rows.is_empty()
                    && rows
                        .iter()
                        .all(|j| j.complexity.is_some() && !j.probing_complexity)
            }
        };
        let cmds = st.inject(ctx, raw, &cond);
        self.selftest = Some(st);
        for c in cmds {
            match c {
                Cmd::LoadFake(n) => {
                    if let Backend::Fake(f) = &self.backend {
                        f.load(n);
                    }
                }
                Cmd::AddFiles => {
                    let files: Vec<PathBuf> = std::env::var("VIDCOMP_SELFTEST_FILES")
                        .unwrap_or_default()
                        .split(';')
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .collect();
                    self.add_paths(files);
                }
                Cmd::Log(name) => self.log_state(name),
                Cmd::Shot(name) => log::info!("SHOT {name}"),
                Cmd::RequestClose => self.close_requested = true,
                Cmd::Fail(m) => log::error!("SELFTEST FAIL {m}"),
                Cmd::Expect(key, want, equal) => self.check(self.expect(key, want, equal)),
                Cmd::RememberPlans => {
                    self.selftest_plans = self.rows.iter().map(|j| j.plan_label()).collect();
                }
                Cmd::ExpectPlansChanged => {
                    let now: Vec<String> = self.rows.iter().map(|j| j.plan_label()).collect();
                    let changed = now
                        .iter()
                        .zip(&self.selftest_plans)
                        .filter(|(a, b)| a != b)
                        .count();
                    self.check(if changed > 0 {
                        Ok(format!(
                            "{changed} of {} plans changed, row 0: {:?} -> {:?}",
                            now.len(),
                            self.selftest_plans.first(),
                            now.first()
                        ))
                    } else {
                        Err(format!("no plan changed ({:?})", now.first()))
                    });
                }
                Cmd::NextPick(p) => self.selftest_pick = p.map(PathBuf::from),
                Cmd::CheckEncoderList => self.check(self.check_encoder_list(ctx)),
                Cmd::CheckSaved => self.check(self.check_saved()),
                Cmd::CheckSendToFile(want) => self.check(check_sendto_file(want)),
                Cmd::ExpectContains(key, part) => {
                    let got = self.value_of(key);
                    self.check(match got.as_str() {
                        Some(t) if t.contains(part) => Ok(format!("{key} = {got} (has {part:?})")),
                        _ => Err(format!("{key} = {got}, expected to contain {part:?}")),
                    });
                }
                Cmd::UpdateMode(m) => match &self.selftest_github {
                    Some(gh) => gh.set_mode(m),
                    None => self.check(Err("no fake GitHub (VIDCOMP_UPDATE_TEST)".into())),
                },
                Cmd::UpdateStartupCheck => self.updates.test_startup_check(),
                Cmd::CheckDownloadDir(want) => self.check(check_download_dir(want)),
                Cmd::LoseGpu => match crate::host::startup::TEST_DEVICE.get() {
                    Some(device) => {
                        log::info!("selftest: destroying the GPU device");
                        device.destroy();
                    }
                    None => self.check(Err("no GPU device (CPU host?)".into())),
                },
                Cmd::LoadEdit => {
                    let edit = std::env::var("VIDCOMP_SELFTEST_EDIT")
                        .map_err(|e| e.to_string())
                        .and_then(|p| std::fs::read_to_string(p).map_err(|e| e.to_string()))
                        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()));
                    let result = match (edit, self.rows.first()) {
                        (Ok(e), Some(j)) => {
                            let e = std::sync::Arc::new(e);
                            match self.backend.set_edit(j.id, vidcomp_core::Trim::NONE, e) {
                                true => Ok("the edit is set".to_owned()),
                                false => Err("the edit was refused".to_owned()),
                            }
                        }
                        (Err(e), _) => Err(format!("VIDCOMP_SELFTEST_EDIT: {e}")),
                        (_, None) => Err("no row for the edit".to_owned()),
                    };
                    self.check(result);
                }
                Cmd::SeekMs(ms) => {
                    if let Some(e) = &mut self.editor {
                        e.test_seek(f64::from(ms) / 1000.0);
                    }
                }
                Cmd::LogTimes(name) => {
                    if let Some(e) = &mut self.editor {
                        log::info!("TIMES {name}: {}", e.test_times());
                    }
                }
                Cmd::LogRect(name) => {
                    let ppp = ctx.pixels_per_point();
                    if let Some(p) = probed(ctx, name) {
                        let r = p.rect * ppp;
                        log::info!(
                            "RECT {name} {} {} {} {}",
                            r.left(),
                            r.top(),
                            r.width(),
                            r.height()
                        );
                    }
                }
                Cmd::Panic => {
                    log::info!("selftest: panicking on the UI thread");
                    // The point of the test: the app must turn this into a clean crash.
                    panic!("selftest panic");
                }
            }
        }
    }

    fn check(&self, result: Result<String, String>) {
        match result {
            Ok(m) => log::info!("CHECK ok: {m}"),
            Err(m) => log::error!("SELFTEST FAIL {m}"),
        }
    }

    /// The current value of a checkable key (see `Cmd::Expect`).
    fn value_of(&self, key: &str) -> Value {
        if let Some(k) = key.strip_prefix("ui.") {
            // Dotted paths reach into objects: `ui.update.skipped_version`.
            let mut parts = k.split('.');
            let first = parts.next().unwrap_or_default();
            let mut v = self.ui_state.map.get(first);
            for p in parts {
                v = v.and_then(|o| o.get(p));
            }
            return v.cloned().unwrap_or(Value::Null);
        }
        if key.starts_with("update.") {
            return self.updates.test_value(key, self.running);
        }
        if let Some(k) = key.strip_prefix("editor.") {
            return self
                .editor
                .as_ref()
                .map_or(Value::Null, |e| e.test_value(k));
        }
        // What the editor stored in the first row: `edit:/cuts/0/start`, `trim:/0`.
        if let Some(j) = self.rows.first() {
            let stored = if let Some(p) = key.strip_prefix("edit:") {
                serde_json::to_value(&*j.edit).ok().map(|v| (v, p))
            } else if let Some(p) = key.strip_prefix("trim:") {
                serde_json::to_value(j.trim).ok().map(|v| (v, p))
            } else {
                None
            };
            if let Some((v, p)) = stored {
                return v.pointer(p).cloned().unwrap_or(Value::Null);
            }
        }
        match key {
            "view.editor" => self.editor.is_some().into(),
            "view.rows" => self.rows.len().into(),
            "view.selected" => self.queue_view.selected().len().into(),
            "view.status" => self.status.clone().into(),
            "view.running" => self.running.into(),
            "view.dialogs" => self.dialogs.len().into(),
            "view.trim_dialog" => self.queue_view.dialog_open().into(),
            "view.zoom" => f64::from(self.ctx.zoom_factor()).into(),
            "view.trimmed" => self
                .rows
                .iter()
                .filter(|j| j.trim != vidcomp_core::Trim::NONE)
                .count()
                .into(),
            "view.picks" => self.selftest_picks.into(),
            "view.same_dir" => Value::Bool(self.settings_view.state.same_dir),
            "view.sendto" => self
                .settings_view
                .state
                .sendto
                .installed()
                .map_or(Value::Null, Value::Bool),
            _ => self
                .settings
                .to_json()
                .get(key)
                .cloned()
                .unwrap_or(Value::Null),
        }
    }

    fn expect(&self, key: &str, want: &str, equal: bool) -> Result<String, String> {
        let want: Value =
            serde_json::from_str(want).map_err(|e| format!("bad expectation {want}: {e}"))?;
        let got = self.value_of(key);
        let same = match (got.as_f64(), want.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-9,
            _ => got == want,
        };
        let op = if equal { "==" } else { "!=" };
        if same == equal {
            Ok(format!("{key} = {got} ({op} {want})"))
        } else {
            Err(format!("{key} = {got}, expected {op} {want}"))
        }
    }

    /// Every encoder the detection found is selectable, every other one greyed.
    fn check_encoder_list(&self, ctx: &egui::Context) -> Result<String, String> {
        let Some(found) = &self.encoders else {
            return Err("encoder detection has not finished".into());
        };
        let mut off = Vec::new();
        for e in &ENCODERS {
            let name = format!("encoder={}", e.name);
            let p = probed(ctx, &name).ok_or_else(|| format!("no item '{name}' in the list"))?;
            let detected = found.iter().any(|f| f.name == e.name);
            if p.enabled != detected {
                return Err(format!(
                    "'{name}' enabled={} detected={detected}",
                    p.enabled
                ));
            }
            if !detected {
                off.push(e.name);
            }
        }
        Ok(format!("encoder list: unavailable {off:?}"))
    }

    /// settings.json on disk holds what the app has (the 800 ms auto-save ran).
    fn check_saved(&self) -> Result<String, String> {
        let path = vidcomp_core::config_path();
        let saved = vidcomp_core::Config::load_from(&path);
        if saved.settings != self.settings {
            return Err(format!(
                "saved settings differ: {} vs {}",
                saved.settings.to_json(),
                self.settings.to_json()
            ));
        }
        for k in [
            crate::persist::keys::PLAY_SOUND,
            crate::persist::keys::OPEN_FOLDER,
            crate::persist::keys::UPDATE,
        ] {
            if saved.ui.get(k) != self.ui_state.map.get(k) {
                return Err(format!("saved ui.{k} differs"));
            }
        }
        Ok(format!("{} holds the current settings", path.display()))
    }

    pub(super) fn log_state(&self, name: &str) {
        let mut counts = std::collections::BTreeMap::<&str, usize>::new();
        for j in &self.rows {
            *counts.entry(j.status.as_str()).or_default() += 1;
        }
        let selected: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, j)| self.queue_view.selected().contains(&j.id))
            .map(|(i, _)| i)
            .collect();
        let s = &self.settings;
        log::info!(
            "selftest {name}: renderer={} rows={} {counts:?} selected={selected:?} running={} \
             overall={:.3} status='{}' dialogs={} trim_dialog={} tab={} target={:?}/{}{:?} \
             encoder={} turbo={} window={:?} ppp={} settings_width={}",
            self.renderer.label(),
            self.rows.len(),
            self.running,
            self.overall,
            self.status,
            self.dialogs.len(),
            self.queue_view.dialog_open(),
            self.settings_view.tab,
            s.target_mode,
            s.target_size,
            s.size_unit,
            s.encoder,
            s.turbo,
            self.window,
            self.ctx.pixels_per_point(),
            self.settings_width,
        );
        log::info!("selftest {name}: settings {}", s.to_json());
        for (i, j) in self.rows.iter().take(10).enumerate() {
            log::info!(
                "selftest {name}: row {i}: {} | {} | {} | {} | {}",
                j.name,
                j.plan_label(),
                j.trim_label(),
                j.progress_label(),
                j.result_label()
            );
        }
    }
}

/// The test "Send to" folder (`VIDCOMP_SENDTO_DIR`) has (or lacks) a shortcut to this exe.
fn check_sendto_file(want: bool) -> Result<String, String> {
    let dir = std::env::var_os("VIDCOMP_SENDTO_DIR")
        .map(PathBuf::from)
        .ok_or("VIDCOMP_SENDTO_DIR is not set")?;
    let lnk = dir.join(vidcomp_shell::SHORTCUT_NAME);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let points_here = vidcomp_shell::read_shortcut(&lnk).is_ok_and(|l| {
        l.target
            .to_string_lossy()
            .eq_ignore_ascii_case(&exe.to_string_lossy())
    });
    if points_here == want {
        Ok(format!("{} -> this exe: {points_here}", lnk.display()))
    } else {
        Err(format!(
            "{}: expected {want}, got {points_here}",
            lnk.display()
        ))
    }
}

/// The update download folder (next to settings.json in update tests) holds exactly the fake
/// installer with its full size (`want`), or no file at all.
fn check_download_dir(want: bool) -> Result<String, String> {
    use crate::selftest::fake_github::{INSTALLER_NAME, INSTALLER_SIZE};
    let dir = vidcomp_core::config_path()
        .parent()
        .map(|d| d.join("update-download"))
        .ok_or("no config folder")?;
    let mut files: Vec<(String, u64)> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| {
                    let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                    (e.file_name().to_string_lossy().into_owned(), len)
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let expected: Vec<(String, u64)> = if want {
        vec![(INSTALLER_NAME.to_owned(), INSTALLER_SIZE as u64)]
    } else {
        Vec::new()
    };
    if files == expected {
        Ok(format!("{} holds {files:?}", dir.display()))
    } else {
        Err(format!(
            "{} holds {files:?}, expected {expected:?}",
            dir.display()
        ))
    }
}
