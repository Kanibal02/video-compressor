//! A stand-in for `vidcomp_queue::Queue` that shows every row state without ffmpeg: rows
//! with real plans (made by vidcomp-core from invented media info), a simulated run that
//! reports progress ~10 times a second through the same wake-up path, failures and cancels.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use vidcomp_core::{
    Action, AudioStream, Edit, EncodeResult, EncoderSpec, MediaInfo, Settings, Trim,
    available_encoders, make_plan,
};
use vidcomp_queue::{JobId, JobStatus, JobView, Overall, RunSummary, StartError};

/// Seconds one fake encode takes.
const ENCODE_SECONDS: f64 = 2.0;

struct State {
    jobs: Vec<JobView>,
    settings: Settings,
    next_id: JobId,
    run: Option<Run>,
    summary: Option<RunSummary>,
}

struct Run {
    ids: Vec<JobId>,
    started: Instant,
    cancel: Arc<AtomicBool>,
}

pub struct FakeQueue {
    state: Mutex<State>,
    revision: AtomicU64,
    notify: Box<dyn Fn() + Send + Sync>,
    encoders: Mutex<Option<Vec<&'static EncoderSpec>>>,
}

fn media(i: usize, path: &Path) -> MediaInfo {
    let (w, h, fps, frac) = [
        (2560, 1440, 60.0, "60/1"),
        (1920, 1080, 60.0, "60/1"),
        (3840, 2160, 30.0, "30/1"),
        (1920, 1080, 120.0, "120/1"),
        (1080, 1920, 30.0, "30/1"),
    ][i % 5];
    let duration = 20.0 + ((i * 37) % 300) as f64;
    let kbps = [40_000u64, 12_000, 60_000, 20_000, 8_000][i % 5];
    MediaInfo {
        path: path.to_string_lossy().into_owned(),
        size: kbps * 1000 / 8 * duration as u64,
        duration,
        width: w,
        height: h,
        fps,
        fps_frac: frac.into(),
        vcodec: ["h264", "hevc", "av1"][i % 3].into(),
        pix_fmt: "yuv420p".into(),
        bit_depth: 8,
        rotation: 0,
        gpu_rotatable: false,
        hdr: i % 11 == 4,
        color_trc: String::new(),
        color_primaries: String::new(),
        color_space: String::new(),
        variable_fps: false,
        vbitrate: Some(kbps * 1000),
        audio: (0..(1 + i % 3) as u32)
            .map(|index| AudioStream {
                index,
                codec: "aac".into(),
                channels: 2,
                bitrate: Some(160_000),
            })
            .collect(),
    }
}

/// Names that exercise the font fallback (emoji, CJK, accents) as file names do.
fn fake_name(i: usize) -> String {
    let games = [
        "Valorant",
        "Apex",
        "CS2",
        "Minecraft",
        "Fortnite",
        "Overwatch 2",
        "Rocket League",
    ];
    match i {
        1 => "Clutch 1v5 🔥 ace.mp4".into(),
        4 => "日本語のクリップ.mkv".into(),
        6 => "Ünïcödé café montage.mov".into(),
        // Very long names must be elided in the middle (the extension stays visible) and
        // must not widen dialogs.
        11 => format!(
            "{} - final final v3 (really final) - with commentary and the director's cut.mp4",
            "A very long recording name from the tournament grand finals ".repeat(3)
        ),
        _ => format!(
            "{} {:04}-{:02}-{:02} {:02}-{:02}-{:02}.mp4",
            games[i % games.len()],
            2026,
            1 + i % 12,
            1 + i % 28,
            i % 24,
            (i * 7) % 60,
            (i * 13) % 60
        ),
    }
}

impl FakeQueue {
    pub fn new(settings: Settings, notify: Box<dyn Fn() + Send + Sync>) -> Arc<Self> {
        let me = Arc::new(Self {
            state: Mutex::new(State {
                jobs: Vec::new(),
                settings,
                next_id: 1,
                run: None,
                summary: None,
            }),
            revision: AtomicU64::new(1),
            notify,
            encoders: Mutex::new(None),
        });
        // Real detection (seconds of test encodes, so off this thread), so the codec
        // buttons behave as they would on this PC.
        let weak = Arc::downgrade(&me);
        let spawned = std::thread::Builder::new()
            .name("fake-detect".into())
            .spawn(move || {
                let found = available_encoders();
                if let Some(me) = weak.upgrade() {
                    *me.encoders.lock().unwrap_or_else(|e| e.into_inner()) = Some(found);
                    me.changed();
                }
            });
        if let Err(e) = spawned {
            log::error!("fake encoder detection: {e}");
        }
        me
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        (self.notify)();
    }

    /// `count` rows in assorted states: mostly ready with plans, one analysing, one whose
    /// file could not be read, one trimmed.
    pub fn load(&self, count: usize) {
        let mut st = self.lock();
        for i in 0..count {
            let id = st.next_id;
            st.next_id += 1;
            let path: Arc<Path> =
                PathBuf::from(format!("C:\\Videos\\Captures\\{}", fake_name(i))).into();
            let mut v = view(id, &path);
            match i {
                3 => {
                    v.status = JobStatus::Failed;
                    v.error = "Can't read file: ffprobe found no video stream".into();
                }
                5 => v.status = JobStatus::Analysing,
                _ => {
                    let info = media(i, &path);
                    if i % 4 != 2 {
                        v.complexity = Some(0.008 + (i % 7) as f64 * 0.009);
                    }
                    if i == 7 {
                        v.trim = Trim::new(Some(5.0), Some(15.0));
                    }
                    v.info = Some(Arc::new(info));
                    v.status = JobStatus::Ready;
                    v.probing_complexity = i == 9;
                }
            }
            st.jobs.push(v);
        }
        let s = st.settings.clone();
        replan(&mut st, &s);
        drop(st);
        self.changed();
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    pub fn snapshot(&self) -> Vec<JobView> {
        self.lock().jobs.clone()
    }

    pub fn encoders(&self) -> Option<Vec<&'static EncoderSpec>> {
        self.encoders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_running(&self) -> bool {
        self.lock().run.is_some()
    }

    pub fn add_paths(&self, paths: &[PathBuf], _settings: &Settings) -> usize {
        let n = vidcomp_queue::collect_video_files(paths).len();
        if n > 0 {
            self.load(n);
        }
        n
    }

    pub fn set_settings(&self, settings: &Settings) {
        let mut st = self.lock();
        st.settings = settings.clone();
        replan(&mut st, settings);
        drop(st);
        self.changed();
    }

    pub fn set_trim(&self, id: JobId, trim: Trim) -> bool {
        self.set_edit(id, trim, None)
    }

    pub fn set_edit(&self, id: JobId, trim: Trim, edit: Option<Arc<Edit>>) -> bool {
        let mut st = self.lock();
        let s = st.settings.clone();
        let Some(j) = st.jobs.iter_mut().find(|j| j.id == id) else {
            return false;
        };
        if j.status.is_busy() || j.info.is_none() {
            return false;
        }
        j.trim = trim;
        if let Some(edit) = edit {
            j.edit = edit;
        }
        if j.status.is_finished() {
            j.status = JobStatus::Ready;
            j.result = None;
            j.error = "".into();
            j.progress = 0.0;
        }
        plan_one(j, &s);
        drop(st);
        self.changed();
        true
    }

    pub fn reset(&self, ids: &[JobId]) -> usize {
        let mut st = self.lock();
        let s = st.settings.clone();
        let mut n = 0;
        for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            if j.status.is_finished() && j.info.is_some() {
                j.status = JobStatus::Ready;
                j.result = None;
                j.error = "".into();
                j.progress = 0.0;
                j.plan = None;
                plan_one(j, &s);
                n += 1;
            }
        }
        drop(st);
        if n > 0 {
            self.changed();
        }
        n
    }

    fn remove_where(&self, pred: impl Fn(&JobView) -> bool) -> usize {
        let mut st = self.lock();
        let before = st.jobs.len();
        st.jobs.retain(|j| !pred(j));
        let n = before - st.jobs.len();
        drop(st);
        if n > 0 {
            self.changed();
        }
        n
    }

    pub fn remove(&self, ids: &[JobId]) -> usize {
        self.remove_where(|j| ids.contains(&j.id) && !j.status.is_busy())
    }

    pub fn clear_finished(&self) -> usize {
        self.remove_where(|j| j.status.is_finished())
    }

    pub fn clear_all(&self) -> usize {
        if self.is_running() {
            self.clear_finished()
        } else {
            self.remove_where(|_| true)
        }
    }

    pub fn start(self: &Arc<Self>, settings: &Settings) -> Result<usize, StartError> {
        let mut st = self.lock();
        if st.run.is_some() {
            return Err(StartError::AlreadyRunning);
        }
        st.settings = settings.clone();
        let ids: Vec<JobId> = st
            .jobs
            .iter()
            .filter(|j| j.status.can_start())
            .map(|j| j.id)
            .collect();
        if ids.is_empty() {
            return Err(if st.jobs.iter().any(|j| j.status == JobStatus::Done) {
                StartError::AllDone
            } else {
                StartError::NothingToDo
            });
        }
        for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            j.status = JobStatus::Queued;
            j.in_run = true;
            j.progress = 0.0;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        st.run = Some(Run {
            ids: ids.clone(),
            started: Instant::now(),
            cancel: Arc::clone(&cancel),
        });
        let parallel = usize::try_from(settings.parallel_jobs.clamp(1, 6)).unwrap_or(1);
        drop(st);
        self.changed();
        let me = Arc::clone(self);
        let n = ids.len();
        let spawned = std::thread::Builder::new()
            .name("fake-run".into())
            .spawn(move || me.simulate(&ids, parallel, &cancel));
        if let Err(e) = spawned {
            log::error!("fake run thread: {e}");
        }
        Ok(n)
    }

    fn simulate(&self, ids: &[JobId], parallel: usize, cancel: &AtomicBool) {
        let tick = Duration::from_millis(100);
        let step = tick.as_secs_f64() / ENCODE_SECONDS;
        loop {
            std::thread::sleep(tick);
            let mut st = self.lock();
            let cancelled = cancel.load(Ordering::SeqCst);
            let mut active = 0;
            for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
                match j.status {
                    JobStatus::Encoding if cancelled => j.status = JobStatus::Cancelled,
                    JobStatus::Queued if cancelled => j.status = JobStatus::Cancelled,
                    JobStatus::Encoding => {
                        j.progress = (j.progress + step).min(1.0);
                        j.speed = Some(3.1 + (j.id % 5) as f64 * 0.7);
                        j.stage = if j.progress < 0.15 {
                            "Pass 1/2"
                        } else if j.id % 7 == 3 {
                            // A long stage text, as an overshoot retry gives (progress cell fit).
                            "Pass 2/2 (retry 2/3)"
                        } else {
                            "Encoding"
                        }
                        .into();
                        if j.progress >= 1.0 {
                            finish(j);
                        } else {
                            active += 1;
                        }
                    }
                    _ => {}
                }
            }
            if !cancelled {
                for j in st.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
                    if active >= parallel {
                        break;
                    }
                    if j.status == JobStatus::Queued {
                        j.status = JobStatus::Encoding;
                        j.started = Some(Instant::now());
                        j.stage = "Analysing".into();
                        j.output = format!("{}_out.mp4", j.path.display()).into();
                        active += 1;
                    }
                }
            }
            let finished = active == 0;
            if finished {
                end_run(&mut st);
            }
            drop(st);
            self.changed();
            if finished {
                return;
            }
        }
    }

    pub fn stop(&self) {
        let st = self.lock();
        if let Some(run) = &st.run {
            run.cancel.store(true, Ordering::SeqCst);
        }
    }

    pub fn overall(&self) -> Option<Overall> {
        let st = self.lock();
        let run = st.run.as_ref()?;
        let (mut total, mut prog, mut active, mut finished, mut speed) = (0.0, 0.0, 0, 0, 0.0);
        for j in st.jobs.iter().filter(|j| run.ids.contains(&j.id)) {
            let d = j.plan.as_ref().map_or(1.0, |p| p.duration);
            total += d;
            if j.status.is_finished() {
                prog += d;
                finished += 1;
            } else if j.status == JobStatus::Encoding {
                prog += d * j.progress;
                active += 1;
                speed += j.speed.unwrap_or(0.0);
            }
        }
        let fraction = if total > 0.0 { prog / total } else { 0.0 };
        let elapsed = run.started.elapsed().as_secs_f64();
        Some(Overall {
            fraction,
            active,
            finished,
            total: run.ids.len(),
            speed: (speed != 0.0).then_some(speed),
            eta: (fraction > 0.03).then(|| elapsed / fraction - elapsed),
            elapsed,
            // Shows the shared-encoder warning in the screenshots.
            encoder_busy: Some((1, 23)),
        })
    }

    pub fn take_run_summary(&self) -> Option<RunSummary> {
        self.lock().summary.take()
    }
}

fn view(id: JobId, path: &Arc<Path>) -> JobView {
    JobView {
        id,
        path: Arc::clone(path),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into(),
        status: JobStatus::Analysing,
        info: None,
        complexity: None,
        probing_complexity: false,
        trim: Trim::NONE,
        edit: Arc::default(),
        plan: None,
        progress: 0.0,
        speed: None,
        stage: "".into(),
        result: None,
        error: "".into(),
        output: "".into(),
        in_run: false,
        started: None,
    }
}

fn plan_one(j: &mut JobView, s: &Settings) {
    if let Some(info) = &j.info {
        let waiting = matches!(j.status, JobStatus::Ready | JobStatus::Queued);
        if waiting || j.plan.is_none() {
            let cx = if s.smart_probe { j.complexity } else { None };
            j.plan = Some(Arc::new(make_plan(info, s, cx, j.trim)));
        }
    }
}

fn replan(st: &mut State, s: &Settings) {
    for j in st.jobs.iter_mut().filter(|j| !j.in_run) {
        plan_one(j, s);
    }
}

fn finish(j: &mut JobView) {
    j.progress = 1.0;
    // One encode fails, as a busy GPU encoder would.
    if j.name.contains("Overwatch 2 2026-01") {
        j.status = JobStatus::Failed;
        j.error = "OpenEncodeSessionEx failed: incompatible client key (21)\n\
                   The GPU encoder stayed busy (another app is using all NVENC sessions)."
            .into();
        return;
    }
    let target = j
        .plan
        .as_ref()
        .and_then(|p| p.est_bytes())
        .unwrap_or(9_000_000);
    // Every 7th encode lands over the target (the orange result and its warning).
    let over_target = action_is_encode(j) && j.id.is_multiple_of(7);
    let fill = if over_target {
        1.05
    } else {
        0.965 + (j.id % 4) as f64 * 0.008
    };
    let size = (target as f64 * fill) as u64;
    let action = j.plan.as_ref().map_or(Action::Encode, |p| p.action);
    let elapsed = j
        .started
        .map_or(ENCODE_SECONDS, |t| t.elapsed().as_secs_f64());
    j.status = JobStatus::Done;
    j.result = Some(Arc::new(EncodeResult {
        output: j.output.to_string(),
        size,
        attempts: if j.id.is_multiple_of(9) { 2 } else { 1 },
        elapsed,
        speed: j.plan.as_ref().map_or(1.0, |p| p.duration) / elapsed.max(0.1),
        over_target,
        gpu_fallback: j.id.is_multiple_of(13),
        requested_kbps: j.plan.as_ref().and_then(|p| p.video_kbps),
    }));
    if action == Action::Skip {
        j.output = "".into();
    }
}

fn action_is_encode(j: &JobView) -> bool {
    j.plan.as_ref().is_some_and(|p| p.action == Action::Encode)
}

fn end_run(st: &mut State) {
    let Some(run) = st.run.take() else { return };
    let mut s = RunSummary {
        total: run.ids.len(),
        done: 0,
        failed: 0,
        cancelled: 0,
        source_bytes: 0,
        output_bytes: 0,
        elapsed: run.started.elapsed(),
        first_output: None,
    };
    for j in st.jobs.iter_mut().filter(|j| run.ids.contains(&j.id)) {
        j.in_run = false;
        match j.status {
            JobStatus::Done => {
                s.done += 1;
                s.source_bytes += j.info.as_ref().map_or(0, |i| i.size);
                s.output_bytes += j.result.as_ref().map_or(0, |r| r.size);
                if s.first_output.is_none() {
                    s.first_output = j.result.as_ref().map(|r| r.output.clone());
                }
            }
            JobStatus::Failed => s.failed += 1,
            JobStatus::Cancelled => s.cancelled += 1,
            _ => {}
        }
    }
    st.summary = Some(s);
}
