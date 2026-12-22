//! The queue itself: shared state behind one mutex, two analysis workers, one coordinator
//! thread per run with `parallel_jobs` encode workers, and a notifier thread.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use vidcomp_core::{
    Calibration, CancelToken, Edit, EncoderSpec, MediaInfo, Plan, Settings, Trim,
    analyze_complexity, analyze_segments, available_encoders, cached_available_encoders,
    encode_edit, make_edit_plan, nvenc_load, output_path_for, prewarm_tools, probe, segments,
};

use crate::job::{Job, JobId, JobStatus, JobView};
use crate::notify::{Notifier, Notify};
use crate::paths::{collect_video_files, normcase, normpath};
use crate::report::{Overall, RunSummary, StartError};

/// Same as the Python `analysis_pool`: ffprobe and complexity probes two at a time.
const ANALYSIS_WORKERS: usize = 2;
/// The GPU-encoder load is sampled this long after a start, before our own encode sessions
/// have opened, so it only sees other apps.
const NVENC_CHECK_DELAY: Duration = Duration::from_millis(300);

enum Task {
    Probe(JobId),
    Complexity(JobId),
}

impl Task {
    fn job(&self) -> JobId {
        match self {
            Task::Probe(id) | Task::Complexity(id) => *id,
        }
    }
}

struct Run {
    seq: u64,
    jobs: Vec<JobId>,
    settings: Arc<Settings>,
    started: Instant,
    encoder_busy: Option<(u32, u32)>,
    /// Run jobs the user removed from the list mid-run (finished ones only); they still
    /// count in the totals and the summary, as in Python where the run held the objects.
    removed: Vec<Job>,
}

impl Run {
    fn find<'a>(&'a self, jobs: &'a [Job], id: JobId) -> Option<&'a Job> {
        jobs.iter()
            .find(|j| j.id == id)
            .or_else(|| self.removed.iter().find(|j| j.id == id))
    }
}

struct State {
    /// In row order.
    jobs: Vec<Job>,
    settings: Settings,
    encoders: Option<Vec<&'static EncoderSpec>>,
    run: Option<Run>,
    tasks: VecDeque<Task>,
    analysis_workers: usize,
    summary: Option<RunSummary>,
    shutdown: bool,
    next_id: JobId,
    run_seq: u64,
    /// Bumped whenever `settings` changes, so plans computed outside the lock for older
    /// settings are recognised and dropped (see [`Replan`]).
    settings_gen: u64,
}

/// What one job's plan is computed from. A plan made outside the lock is only stored if the
/// job still has exactly these inputs.
struct ReplanItem {
    id: JobId,
    info: Arc<MediaInfo>,
    complexity: Option<f64>,
    trim: Trim,
    edit: Arc<Edit>,
    plan: Option<Arc<Plan>>,
}

impl ReplanItem {
    fn still_matches(&self, job: &Job) -> bool {
        job.wants_plan()
            && !job.in_run
            && job.trim == self.trim
            && (Arc::ptr_eq(&job.edit, &self.edit) || job.edit == self.edit)
            && job.complexity.map(f64::to_bits) == self.complexity.map(f64::to_bits)
            && job
                .info
                .as_ref()
                .is_some_and(|i| Arc::ptr_eq(i, &self.info))
    }
}

/// A settings change being applied in three steps, so the planning (about 7 us per row,
/// 33 ms for 5000 rows) doesn't hold the queue's lock and stall the UI's snapshot:
/// [`State::begin_settings`] (locked) stores the settings and lists the rows to plan,
/// [`Replan::compute`] (unlocked) plans them, [`State::finish_settings`] (locked) stores
/// the plans of rows that didn't change meanwhile.
struct Replan {
    generation: u64,
    settings: Settings,
    items: Vec<ReplanItem>,
}

impl Replan {
    fn compute(&mut self) {
        let s = &self.settings;
        for item in &mut self.items {
            let cx = if s.smart_probe { item.complexity } else { None };
            item.plan = Some(Arc::new(make_edit_plan(
                &item.info, s, cx, item.trim, &item.edit,
            )));
        }
    }
}

impl State {
    fn job(&self, id: JobId) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    fn job_mut(&mut self, id: JobId) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    /// Python `_start_complexity`: marks the job as probing right away so nothing else
    /// starts a second probe, then queues the work.
    fn queue_complexity(&mut self, id: JobId) {
        if let Some(job) = self.job_mut(id) {
            job.probes_pending += 1;
            self.tasks.push_back(Task::Complexity(id));
        }
    }

    /// Queues probes for analysed jobs whose complexity is unknown and not being measured.
    fn queue_missing_complexity(&mut self) {
        let ids: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|j| {
                j.info.is_some()
                    && j.uses_complexity()
                    && j.complexity.is_none()
                    && j.probes_pending == 0
            })
            .map(|j| j.id)
            .collect();
        for id in ids {
            self.queue_complexity(id);
        }
    }

    /// Replans one job with the settings that apply to it.
    fn refresh(&mut self, id: JobId) {
        let State {
            jobs,
            settings,
            run,
            ..
        } = self;
        if let Some(job) = jobs.iter_mut().find(|j| j.id == id) {
            let s = match run {
                Some(r) if job.in_run => &*r.settings,
                _ => &*settings,
            };
            job.refresh_plan(s);
        }
    }

    /// Takes new settings; replans every job outside the active run (Python `_replan_all`)
    /// and, when smart probing was just switched on, queues the missing complexity probes.
    /// Returns false if nothing changed.
    fn apply_settings(&mut self, new: &Settings) -> bool {
        if self.settings == *new {
            return false;
        }
        self.store_settings(new);
        let State { jobs, settings, .. } = self;
        for job in jobs.iter_mut().filter(|j| !j.in_run) {
            job.refresh_plan(settings);
        }
        true
    }

    fn store_settings(&mut self, new: &Settings) {
        let probe_switched_on = new.smart_probe && !self.settings.smart_probe;
        self.settings = new.clone();
        self.settings_gen += 1;
        if probe_switched_on {
            self.queue_missing_complexity();
        }
    }

    /// First step of a settings change whose planning runs outside the lock (see
    /// [`Replan`]): takes the settings and lists what [`apply_settings`](Self::apply_settings)
    /// would replan. `None` if nothing changed.
    fn begin_settings(&mut self, new: &Settings) -> Option<Replan> {
        if self.settings == *new {
            return None;
        }
        self.store_settings(new);
        let items = self
            .jobs
            .iter()
            .filter(|j| !j.in_run && j.wants_plan())
            .filter_map(|j| {
                Some(ReplanItem {
                    id: j.id,
                    info: Arc::clone(j.info.as_ref()?),
                    complexity: j.complexity,
                    trim: j.trim,
                    edit: Arc::clone(&j.edit),
                    plan: None,
                })
            })
            .collect();
        Some(Replan {
            generation: self.settings_gen,
            settings: new.clone(),
            items,
        })
    }

    /// Last step: stores the computed plans. A row that changed while the lock was released
    /// (trim, complexity, joined a run, removed) is skipped: whatever changed it has already
    /// replanned it with the new settings, which were in place since the first step. When
    /// the settings changed again meanwhile, everything is dropped: that change replans
    /// every row itself.
    fn finish_settings(&mut self, replan: Replan) {
        if replan.generation != self.settings_gen {
            return;
        }
        let mut plans: HashMap<JobId, ReplanItem> =
            replan.items.into_iter().map(|i| (i.id, i)).collect();
        for job in &mut self.jobs {
            if let Some(item) = plans.remove(&job.id)
                && item.still_matches(job)
                && let Some(plan) = item.plan
            {
                job.plan = Some(plan);
            }
        }
    }

    /// Removes the jobs matching `pred`, keeping removed run jobs for the run's totals.
    fn remove_where(&mut self, pred: impl Fn(&Job) -> bool) -> usize {
        let (gone, keep): (Vec<Job>, Vec<Job>) =
            std::mem::take(&mut self.jobs).into_iter().partition(pred);
        self.jobs = keep;
        let live: HashSet<JobId> = self.jobs.iter().map(|j| j.id).collect();
        self.tasks.retain(|t| live.contains(&t.job()));
        let n = gone.len();
        if let Some(run) = &mut self.run {
            run.removed.extend(gone.into_iter().filter(|j| j.in_run));
        }
        n
    }

    /// Ready, analysing and cancelled jobs, or why there is nothing to start.
    fn startable(&self) -> Result<Vec<JobId>, StartError> {
        if self.run.is_some() {
            return Err(StartError::AlreadyRunning);
        }
        let todo: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|j| j.status.can_start())
            .map(|j| j.id)
            .collect();
        if !todo.is_empty() {
            Ok(todo)
        } else if self.jobs.iter().any(|j| j.status == JobStatus::Done) {
            Err(StartError::AllDone)
        } else {
            Err(StartError::NothingToDo)
        }
    }

    /// Python `stop`: cancels every run job and marks the waiting ones cancelled.
    /// Returns false when no run is active.
    fn cancel_run(&mut self) -> bool {
        let Some(run) = &self.run else { return false };
        let ids = run.jobs.clone();
        for id in ids {
            if let Some(job) = self.job_mut(id) {
                if let Some(token) = &job.token {
                    token.cancel();
                }
                if job.status == JobStatus::Queued {
                    job.status = JobStatus::Cancelled;
                }
            }
        }
        true
    }
}

struct Shared {
    state: Mutex<State>,
    /// Signalled on every state change worker threads may be waiting for: new tasks, a job
    /// analysed, a probe finished, a cancel, the end of a run, shutdown.
    changed: Condvar,
    revision: AtomicU64,
    notifier: Notifier,
    calibration: Calibration,
    /// Threads joined on shutdown (analysis workers and run coordinators).
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock would be a bug in this crate; the state is still
        // usable afterwards, so keep going rather than poisoning every later call.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(guard).unwrap_or_else(|e| e.into_inner())
    }

    /// Call after releasing the lock: wakes waiting workers and the UI.
    fn changed_now(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_all();
        self.notifier.now();
    }

    fn changed_progress(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.notifier.progress();
    }

    fn keep_thread(&self, handle: JoinHandle<()>) {
        let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
        threads.retain(|h| !h.is_finished());
        threads.push(handle);
    }

    /// Starts analysis workers (up to two) when there is queued work.
    fn ensure_analysis_workers(self: &Arc<Self>) {
        let mut st = self.lock();
        while !st.shutdown && !st.tasks.is_empty() && st.analysis_workers < ANALYSIS_WORKERS {
            let shared = Arc::clone(self);
            let spawned = thread::Builder::new()
                .name("vidcomp-analysis".into())
                .spawn(move || analysis_worker(&shared));
            match spawned {
                Ok(handle) => {
                    st.analysis_workers += 1;
                    self.keep_thread(handle);
                }
                // Retried on the next add; the tasks stay queued.
                Err(_) => break,
            }
        }
    }

    fn shutdown(&self) {
        let mut st = self.lock();
        if st.shutdown {
            return;
        }
        st.shutdown = true;
        st.tasks.clear();
        st.cancel_run();
        drop(st);
        self.notifier.stop();
        self.changed.notify_all();
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        let me = thread::current().id();
        for handle in threads {
            if handle.thread().id() != me {
                let _ = handle.join();
            }
        }
    }
}

fn analysis_worker(sh: &Arc<Shared>) {
    loop {
        let task = {
            let mut st = sh.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if let Some(task) = st.tasks.pop_front() {
                    break task;
                }
                st = sh.wait(st);
            }
        };
        match task {
            Task::Probe(id) => analyse(sh, id),
            Task::Complexity(id) => complexity_task(sh, id),
        }
    }
}

/// Python `_analyse`: ffprobe, then (if encoder detection already finished) the complexity
/// probe on the same worker.
fn analyse(sh: &Shared, id: JobId) {
    let path: PathBuf = {
        let st = sh.lock();
        match st.job(id) {
            Some(job) => job.path.to_path_buf(),
            None => return,
        }
    };
    let result = probe(&path);
    let mut st = sh.lock();
    let smart_probe = st.settings.smart_probe;
    let detected = st.encoders.is_some();
    let shutdown = st.shutdown;
    let Some(job) = st.job_mut(id) else { return };
    job.analysed = true;
    let inline = match result {
        Err(e) => {
            job.status = JobStatus::Failed;
            job.error = format!("Can't read file: {e}").into();
            None
        }
        Ok(info) => {
            let info = Arc::new(info);
            job.info = Some(Arc::clone(&info));
            if job.status == JobStatus::Analysing {
                job.status = JobStatus::Ready;
            }
            // Not after shutdown: Drop is joining this thread, and a probe can't be cut short.
            let probe_now = smart_probe
                && detected
                && !shutdown
                && job.complexity.is_none()
                && job.probes_pending == 0;
            if probe_now {
                job.probes_pending += 1;
            }
            probe_now.then(|| (info, job.trim, Arc::clone(&job.edit), job.probe_gen))
        }
    };
    st.refresh(id);
    drop(st);
    sh.changed_now();
    if let Some((info, trim, edit, generation)) = inline {
        measure_complexity(sh, id, &info, trim, &edit, generation);
    }
}

fn complexity_task(sh: &Shared, id: JobId) {
    let mut st = sh.lock();
    if st.shutdown {
        return;
    }
    let Some(job) = st.job_mut(id) else { return };
    let Some(info) = job.info.clone() else {
        job.probes_pending = job.probes_pending.saturating_sub(1);
        drop(st);
        sh.changed_now();
        return;
    };
    let (trim, edit, generation) = (job.trim, Arc::clone(&job.edit), job.probe_gen);
    drop(st);
    sh.changed_now();
    measure_complexity(sh, id, &info, trim, &edit, generation);
}

/// Runs the (blocking) probe and stores the result unless the trim or the cuts changed
/// meanwhile.
/// Skipped once the queue is shutting down: Drop waits for this thread, and a probe can't
/// be interrupted once started.
fn measure_complexity(
    sh: &Shared,
    id: JobId,
    info: &MediaInfo,
    trim: Trim,
    edit: &Edit,
    generation: u64,
) {
    let cx = if sh.lock().shutdown {
        None
    } else if edit.is_empty() {
        analyze_complexity(info, trim)
    } else {
        analyze_segments(info, &segments(info, trim, edit))
    };
    let mut st = sh.lock();
    let Some(job) = st.job_mut(id) else { return };
    job.probes_pending = job.probes_pending.saturating_sub(1);
    if job.probe_gen == generation {
        job.complexity = cx;
    }
    st.refresh(id);
    drop(st);
    sh.changed_now();
}

/// Python `_on_encoders_ready`: probes that waited for detection can start now.
fn encoders_ready(sh: &Arc<Shared>, list: Vec<&'static EncoderSpec>) {
    let mut st = sh.lock();
    if st.shutdown {
        return;
    }
    st.encoders = Some(list);
    if st.settings.smart_probe {
        st.queue_missing_complexity();
    }
    drop(st);
    sh.ensure_analysis_workers();
    sh.changed_now();
}

/// Python `_run_all`: encodes the run's jobs in order on `parallel_jobs` workers, then
/// finishes the run.
fn run_all(sh: &Shared, seq: u64, ids: &[JobId], s: &Settings) {
    let workers = usize::try_from(s.parallel_jobs.max(1))
        .unwrap_or(1)
        .min(ids.len())
        .max(1);
    let next = AtomicUsize::new(0);
    let reserved = Mutex::new(HashSet::new());
    let work = || {
        while let Some(&id) = ids.get(next.fetch_add(1, Ordering::SeqCst)) {
            run_one(sh, id, s, &reserved);
        }
    };
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .filter_map(|_| {
                thread::Builder::new()
                    .name("vidcomp-encode".into())
                    .spawn_scoped(scope, work)
                    .ok()
            })
            .collect();
        if handles.is_empty() {
            work();
        }
        for handle in handles {
            // A panicking worker is a bug; finish_run marks what it left behind.
            let _ = handle.join();
        }
    });
    finish_run(sh, seq);
}

/// Python `_run_one` for one job of the run.
fn run_one(sh: &Shared, id: JobId, s: &Settings, reserved: &Mutex<HashSet<String>>) {
    let mut st = sh.lock();
    let Some(token) = st.job(id).and_then(|j| j.token.clone()) else {
        return;
    };
    let stop = |st: &State| st.shutdown || token.is_cancelled();

    // Wait for ffprobe (it may still be in the analysis queue).
    let info = loop {
        if stop(&st) {
            return;
        }
        let Some(job) = st.job(id) else { return };
        if job.analysed {
            break job.info.clone();
        }
        st = sh.wait(st);
    };
    let Some(info) = info else {
        if let Some(job) = st.job_mut(id) {
            job.status = JobStatus::Failed;
        }
        drop(st);
        sh.changed_now();
        return;
    };
    // Wait for a complexity probe the analysis pool is already running for this job.
    loop {
        if stop(&st) {
            return;
        }
        match st.job(id) {
            Some(job) if job.probes_pending == 0 => break,
            Some(_) => st = sh.wait(st),
            None => return,
        }
    }
    let Some(job) = st.job_mut(id) else { return };
    if s.smart_probe && job.uses_complexity() && job.complexity.is_none() {
        job.stage = "Analysing".into();
        job.probes_pending += 1;
        let (trim, edit, generation) = (job.trim, Arc::clone(&job.edit), job.probe_gen);
        drop(st);
        sh.changed_now();
        measure_complexity(sh, id, &info, trim, &edit, generation);
        st = sh.lock();
    }
    if stop(&st) {
        return;
    }
    let Some(job) = st.job(id) else { return };
    let (trim, edit, cx) = (job.trim, Arc::clone(&job.edit), job.complexity);
    drop(st);

    let plan = Arc::new(make_edit_plan(
        &info,
        s,
        if s.smart_probe { cx } else { None },
        trim,
        &edit,
    ));
    let out = {
        let mut reserved = reserved.lock().unwrap_or_else(|e| e.into_inner());
        output_path_for(&info, &plan, s, Some(&mut reserved))
    };

    let mut st = sh.lock();
    // stop() may have marked the job cancelled while the lock was released.
    if stop(&st) {
        return;
    }
    let Some(job) = st.job_mut(id) else { return };
    job.plan = Some(Arc::clone(&plan));
    job.output = out.as_str().into();
    job.status = JobStatus::Encoding;
    job.started = Some(Instant::now());
    job.stage = "Encoding".into();
    drop(st);
    sh.changed_now();

    let mut on_progress = |frac: f64, speed: Option<f64>, stage: &str| {
        let mut st = sh.lock();
        if let Some(job) = st.job_mut(id) {
            job.progress = frac;
            if *job.stage != *stage {
                job.stage = stage.into();
            }
            if let Some(sp) = speed.filter(|v| *v != 0.0) {
                job.speed = Some(sp);
            }
        }
        drop(st);
        sh.changed_progress();
    };
    let result = encode_edit(
        &info,
        &plan,
        s,
        &out,
        trim,
        &edit,
        &sh.calibration,
        Some(&mut on_progress),
        Some(&token),
    );

    let mut st = sh.lock();
    if let Some(job) = st.job_mut(id) {
        match result {
            Ok(r) => {
                job.status = JobStatus::Done;
                job.progress = 1.0;
                // The engine may have had to pick another name (see `encode`).
                if !r.output.is_empty() {
                    job.output = r.output.as_str().into();
                }
                job.result = Some(Arc::new(r));
            }
            Err(e) if e.is_cancelled() => job.status = JobStatus::Cancelled,
            Err(e) => {
                job.status = JobStatus::Failed;
                job.error = e.to_string().into();
            }
        }
    }
    drop(st);
    sh.changed_now();
}

/// Python `_on_run_finished`: ends the run, replans its jobs with the current settings and
/// stores the summary.
fn finish_run(sh: &Shared, seq: u64) {
    let mut st = sh.lock();
    let Some(run) = st.run.take_if(|r| r.seq == seq) else {
        return;
    };
    let State {
        jobs,
        settings,
        summary,
        ..
    } = &mut *st;
    for job in jobs.iter_mut().filter(|j| j.in_run) {
        if job.status.is_busy() {
            // Only reachable if a worker panicked.
            job.status = JobStatus::Failed;
            job.error = "Stopped unexpectedly".into();
        }
        job.in_run = false;
        job.token = None;
        job.refresh_plan(settings);
    }
    let jobs: &[Job] = jobs;
    let mut s = RunSummary {
        total: run.jobs.len(),
        done: 0,
        failed: 0,
        cancelled: 0,
        source_bytes: 0,
        output_bytes: 0,
        elapsed: run.started.elapsed(),
        first_output: None,
    };
    for job in run.jobs.iter().filter_map(|&id| run.find(jobs, id)) {
        match job.status {
            JobStatus::Done => {
                s.done += 1;
                s.source_bytes += job.info.as_ref().map_or(0, |i| i.size);
                let output = job.result.as_ref().filter(|r| !r.output.is_empty());
                s.output_bytes += output.map_or(0, |r| r.size);
                if s.done == 1 {
                    s.first_output = output.map(|r| r.output.clone());
                }
            }
            JobStatus::Failed => s.failed += 1,
            JobStatus::Cancelled => s.cancelled += 1,
            _ => {}
        }
    }
    *summary = Some(s);
    drop(st);
    sh.changed_now();
}

/// The job queue. Cheap to clone (all clones share one queue) and `Send + Sync`, so the UI
/// thread and anything else can hold it. Every method returns quickly; the work happens on
/// background threads. Dropping the last clone cancels running encodes, waits for the
/// worker threads (an in-flight complexity probe can't be interrupted and takes up to a
/// few seconds) and leaves no ffmpeg running.
#[derive(Clone)]
pub struct Queue {
    handle: Arc<Handle>,
}

/// A handle that doesn't keep the queue alive, e.g. for use inside the notify callback.
#[derive(Clone)]
pub struct WeakQueue {
    handle: Weak<Handle>,
}

impl WeakQueue {
    pub fn upgrade(&self) -> Option<Queue> {
        self.handle.upgrade().map(|handle| Queue { handle })
    }
}

struct Handle {
    shared: Arc<Shared>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.shutdown();
    }
}

impl std::fmt::Debug for Queue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Queue")
            .field("revision", &self.revision())
            .finish_non_exhaustive()
    }
}

impl Queue {
    /// Creates the queue and starts encoder detection in the background.
    ///
    /// `settings` are the current settings (later ones come through
    /// [`set_settings`](Self::set_settings)); `calibration` is shared with every encode,
    /// so the caller can save it after a run. `notify` is called from a background thread
    /// after every change; it must not hold a strong `Queue` (use [`WeakQueue`]) or the
    /// queue is never dropped.
    pub fn new(settings: Settings, calibration: Calibration, notify: Option<Notify>) -> Queue {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                jobs: Vec::new(),
                settings,
                encoders: cached_available_encoders(),
                run: None,
                tasks: VecDeque::new(),
                analysis_workers: 0,
                summary: None,
                shutdown: false,
                next_id: 1,
                run_seq: 0,
                settings_gen: 0,
            }),
            changed: Condvar::new(),
            revision: AtomicU64::new(0),
            notifier: Notifier::new(notify),
            calibration,
            threads: Mutex::new(Vec::new()),
        });
        // Probes and encodes start faster once ffmpeg and ffprobe are being kept warm.
        prewarm_tools();
        if shared.lock().encoders.is_none() {
            let sh = Arc::clone(&shared);
            // Not joined on shutdown: it only runs ffmpeg -encoders and 0.2 s test encodes,
            // and its result is ignored once the queue is gone.
            let _ = thread::Builder::new()
                .name("vidcomp-detect".into())
                .spawn(move || encoders_ready(&sh, available_encoders()));
        }
        Queue {
            handle: Arc::new(Handle { shared }),
        }
    }

    fn sh(&self) -> &Arc<Shared> {
        &self.handle.shared
    }

    pub fn downgrade(&self) -> WeakQueue {
        WeakQueue {
            handle: Arc::downgrade(&self.handle),
        }
    }

    /// Adds files and folders (see [`crate::collect_video_files`]); files already in the
    /// queue (same normalised path, case-insensitive on Windows) are skipped. New jobs start
    /// as `Analysing` and are probed in the background. Also takes `settings` as the current
    /// settings. Returns how many jobs were added.
    pub fn add_paths<I, P>(&self, paths: I, settings: &Settings) -> usize
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let files = collect_video_files(paths);
        let sh = self.sh();
        let mut st = sh.lock();
        let mut changed = st.apply_settings(settings);
        let mut existing: HashSet<String> = st.jobs.iter().map(|j| j.key.clone()).collect();
        let mut added = 0;
        for file in files {
            let (path, key) = normalise(&file);
            if !existing.insert(key.clone()) {
                continue;
            }
            let id = st.next_id;
            st.next_id += 1;
            st.jobs.push(Job::new(id, path, key));
            st.tasks.push_back(Task::Probe(id));
            added += 1;
        }
        changed |= added > 0;
        drop(st);
        if changed {
            sh.ensure_analysis_workers();
            sh.changed_now();
        }
        added
    }

    /// New current settings: replans every job outside the active run, and queues missing
    /// complexity probes when smart probing was just switched on. Jobs in the active run
    /// keep the settings the run started with.
    ///
    /// The plans are computed without holding the queue's lock, so a snapshot taken during
    /// a change can still show the previous plans for a moment (the notification comes
    /// when the new ones are in).
    pub fn set_settings(&self, settings: &Settings) {
        let sh = self.sh();
        let Some(mut replan) = sh.lock().begin_settings(settings) else {
            return;
        };
        replan.compute();
        sh.lock().finish_settings(replan);
        sh.ensure_analysis_workers();
        sh.changed_now();
    }

    /// Python `_apply_trim`: sets the trim of an analysed job that isn't queued/encoding,
    /// forgets its complexity (re-measured when smart probing is on) and turns a done,
    /// failed or cancelled job back into a ready one. Returns false if the job can't be
    /// trimmed (unknown, not analysed, or owned by the run).
    pub fn set_trim(&self, id: JobId, trim: Trim) -> bool {
        self.set_edit(id, trim, None)
    }

    /// Like [`Queue::set_trim`], and also replaces what the cut editor changed (`None` keeps
    /// it as it is).
    pub fn set_edit(&self, id: JobId, trim: Trim, edit: Option<Arc<Edit>>) -> bool {
        let sh = self.sh();
        let mut st = sh.lock();
        let smart_probe = st.settings.smart_probe;
        let Some(job) = st.job_mut(id) else {
            return false;
        };
        if job.status.is_busy() || job.info.is_none() {
            return false;
        }
        let edited = edit.is_some();
        let edit = edit.unwrap_or_else(|| Arc::clone(&job.edit));
        // Moving a text or a blur keeps the parts that were measured.
        let measured = edited
            && job.trim == trim
            && job.edit.cuts == edit.cuts
            && (job.complexity.is_some() || job.probes_pending > 0);
        job.trim = trim;
        job.edit = edit;
        let measure = !measured && job.uses_complexity();
        if !measured {
            job.complexity = None;
            job.probe_gen += 1;
        }
        if job.status.is_finished() {
            job.status = JobStatus::Ready;
            job.result = None;
            job.error = "".into();
            job.progress = 0.0;
        }
        if smart_probe && measure {
            st.queue_complexity(id);
        }
        st.refresh(id);
        drop(st);
        sh.ensure_analysis_workers();
        sh.changed_now();
        true
    }

    /// "Reset to ready (compress again)" for the done, failed and cancelled jobs among
    /// `ids` that were analysed. Returns how many were reset.
    pub fn reset(&self, ids: &[JobId]) -> usize {
        let sh = self.sh();
        let mut st = sh.lock();
        let mut n = 0;
        for &id in ids {
            let Some(job) = st.job_mut(id) else { continue };
            if !job.status.is_finished() || job.info.is_none() {
                continue;
            }
            job.status = JobStatus::Ready;
            job.result = None;
            job.error = "".into();
            job.progress = 0.0;
            job.plan = None;
            st.refresh(id);
            n += 1;
        }
        drop(st);
        if n > 0 {
            sh.changed_now();
        }
        n
    }

    /// Removes the jobs among `ids` that aren't queued or encoding. Returns how many.
    pub fn remove(&self, ids: &[JobId]) -> usize {
        let ids: HashSet<JobId> = ids.iter().copied().collect();
        self.remove_where(|j| ids.contains(&j.id) && !j.status.is_busy())
    }

    /// Removes every done, failed and cancelled job.
    pub fn clear_finished(&self) -> usize {
        self.remove_where(|j| j.status.is_finished())
    }

    /// Removes every job; while a run is active only the finished ones (like
    /// [`clear_finished`](Self::clear_finished)).
    pub fn clear_all(&self) -> usize {
        let running = self.sh().lock().run.is_some();
        if running {
            self.clear_finished()
        } else {
            self.remove_where(|_| true)
        }
    }

    fn remove_where(&self, pred: impl Fn(&Job) -> bool) -> usize {
        let sh = self.sh();
        let n = sh.lock().remove_where(pred);
        if n > 0 {
            sh.changed_now();
        }
        n
    }

    /// Starts a run with `settings` (also taken as the current settings): every ready,
    /// analysing and cancelled job becomes `Queued` and is encoded in row order on
    /// `parallel_jobs` workers. The run keeps its own copy of the settings and its own
    /// output-name reservations. Creates the output folder if needed. Returns the number
    /// of jobs in the run.
    pub fn start(&self, settings: &Settings) -> Result<usize, StartError> {
        let sh = self.sh();
        let mut st = sh.lock();
        let changed = st.apply_settings(settings);
        let checked = st.startable();
        let out_dir = st.settings.output_dir.clone();
        drop(st);
        if changed {
            sh.ensure_analysis_workers();
            sh.changed_now();
        }
        checked?;
        if !out_dir.is_empty() && !Path::new(&out_dir).is_dir() {
            std::fs::create_dir_all(&out_dir).map_err(|source| StartError::OutputDir {
                path: out_dir.clone(),
                source,
            })?;
        }

        let mut st = sh.lock();
        // Re-checked: another thread may have changed the queue meanwhile.
        let todo = st.startable()?;
        st.run_seq += 1;
        let seq = st.run_seq;
        let run_settings = Arc::new(st.settings.clone());
        for &id in &todo {
            if let Some(job) = st.job_mut(id) {
                job.status = JobStatus::Queued;
                job.progress = 0.0;
                job.speed = None;
                job.error = "".into();
                job.result = None;
                job.stage = "".into();
                job.token = Some(CancelToken::new());
                job.in_run = true;
            }
        }
        st.run = Some(Run {
            seq,
            jobs: todo.clone(),
            settings: Arc::clone(&run_settings),
            started: Instant::now(),
            encoder_busy: None,
            removed: Vec::new(),
        });
        for &id in &todo {
            st.refresh(id);
        }
        drop(st);

        let checker = Arc::clone(sh);
        let _ = thread::Builder::new()
            .name("vidcomp-nvenc-check".into())
            .spawn(move || check_encoder_load(&checker, seq));

        let runner = Arc::clone(sh);
        let ids = todo.clone();
        let spawned = thread::Builder::new()
            .name("vidcomp-run".into())
            .spawn(move || run_all(&runner, seq, &ids, &run_settings));
        match spawned {
            Ok(handle) => sh.keep_thread(handle),
            Err(e) => {
                let mut st = sh.lock();
                for &id in &todo {
                    if let Some(job) = st.job_mut(id) {
                        job.status = JobStatus::Failed;
                        job.error = format!("Could not start the encoder thread: {e}").into();
                    }
                }
                drop(st);
                finish_run(sh, seq);
            }
        }
        sh.changed_now();
        Ok(todo.len())
    }

    /// Cancels the active run: running encodes are killed, waiting jobs become cancelled.
    /// The run then finishes on its own (see [`take_run_summary`](Self::take_run_summary)).
    pub fn stop(&self) {
        let sh = self.sh();
        let was_running = sh.lock().cancel_run();
        if was_running {
            sh.changed_now();
        }
    }

    pub fn is_running(&self) -> bool {
        self.sh().lock().run.is_some()
    }

    /// Blocks until no run is active, or `timeout` passes; true if idle. For CLIs and
    /// tests; a UI should not call this on its event thread.
    pub fn wait_idle(&self, timeout: Option<Duration>) -> bool {
        let sh = self.sh();
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut st = sh.lock();
        while st.run.is_some() && !st.shutdown {
            st = match deadline {
                None => sh.wait(st),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return false;
                    }
                    sh.changed
                        .wait_timeout(st, d - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
        st.run.is_none()
    }

    /// Live totals of the active run; `None` when nothing is running.
    pub fn overall(&self) -> Option<Overall> {
        let st = self.sh().lock();
        let run = st.run.as_ref()?;
        let mut total_dur = 0.0;
        let mut prog = 0.0;
        let (mut active, mut finished, mut speed) = (0, 0, 0.0);
        for job in run.jobs.iter().filter_map(|&id| run.find(&st.jobs, id)) {
            let d = job.weight();
            total_dur += d;
            if job.status.is_finished() {
                prog += d;
                finished += 1;
            } else if job.status == JobStatus::Encoding {
                prog += d * job.progress;
                active += 1;
                speed += job.speed.unwrap_or(0.0);
            }
        }
        let fraction = if total_dur != 0.0 {
            prog / total_dur
        } else {
            0.0
        };
        let elapsed = run.started.elapsed().as_secs_f64();
        Some(Overall {
            fraction,
            active,
            finished,
            total: run.jobs.len(),
            speed: (speed != 0.0).then_some(speed),
            eta: (fraction > 0.03).then(|| elapsed / fraction - elapsed),
            elapsed,
            encoder_busy: run.encoder_busy,
        })
    }

    /// The summary of the last finished run, handed out once (later calls return `None`
    /// until another run finishes). If it isn't taken before the next run finishes, that
    /// run's summary replaces it.
    pub fn take_run_summary(&self) -> Option<RunSummary> {
        self.sh().lock().summary.take()
    }

    /// All rows in order. Cheap enough to call every frame.
    pub fn snapshot(&self) -> Vec<JobView> {
        self.sh().lock().jobs.iter().map(Job::view).collect()
    }

    pub fn job(&self, id: JobId) -> Option<JobView> {
        self.sh().lock().job(id).map(Job::view)
    }

    pub fn len(&self) -> usize {
        self.sh().lock().jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Increases on every change (including progress). Read it before
    /// [`snapshot`](Self::snapshot): if it's unchanged since the last snapshot, nothing in
    /// the queue changed.
    pub fn revision(&self) -> u64 {
        self.sh().revision.load(Ordering::SeqCst)
    }

    /// Encoders usable on this PC; `None` until background detection finished.
    pub fn encoders(&self) -> Option<Vec<&'static EncoderSpec>> {
        self.sh().lock().encoders.clone()
    }

    /// The calibration shared by all encodes (clones share the table); save it after runs.
    pub fn calibration(&self) -> Calibration {
        self.sh().calibration.clone()
    }

    /// The current settings (as last passed in).
    pub fn settings(&self) -> Settings {
        self.sh().lock().settings.clone()
    }

    /// The settings frozen for the active run.
    pub fn run_settings(&self) -> Option<Arc<Settings>> {
        self.sh()
            .lock()
            .run
            .as_ref()
            .map(|r| Arc::clone(&r.settings))
    }
}

/// Measures the NVENC load from other apps shortly after a start (Python `check_load`).
fn check_encoder_load(sh: &Shared, seq: u64) {
    thread::sleep(NVENC_CHECK_DELAY);
    let still_running = |st: &State| !st.shutdown && st.run.as_ref().is_some_and(|r| r.seq == seq);
    if !still_running(&sh.lock()) {
        return;
    }
    let load = nvenc_load();
    let mut st = sh.lock();
    if !still_running(&st) {
        return;
    }
    if let Some(run) = &mut st.run {
        run.encoder_busy = load;
    }
    drop(st);
    sh.changed_now();
}

/// Python `os.path.abspath` for the stored path and `normcase` of it for duplicate checks.
/// Absolute, so a relative path means the same file whatever the current directory is
/// later (Python's GUI made its arguments absolute before queueing them).
fn normalise(file: &Path) -> (Arc<Path>, String) {
    let absolute;
    let file = match std::path::absolute(file) {
        Ok(p) => {
            absolute = p;
            absolute.as_path()
        }
        // Only for an empty path, which collect_video_files never returns.
        Err(_) => file,
    };
    match file.to_str() {
        Some(s) => {
            let n = normpath(s);
            let key = normcase(&n);
            (Arc::from(Path::new(&n)), key)
        }
        // Not valid Unicode: keep the path untouched so it still opens.
        None => (Arc::from(file), normcase(&file.to_string_lossy())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vidcomp_core::Span;

    fn shared_with(job: Job, settings: Settings, shutdown: bool) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State {
                jobs: vec![job],
                settings,
                // "Detection finished", so analyse() would start the probe inline.
                encoders: Some(Vec::new()),
                run: None,
                tasks: VecDeque::new(),
                analysis_workers: 0,
                summary: None,
                shutdown,
                next_id: 2,
                run_seq: 0,
                settings_gen: 0,
            }),
            changed: Condvar::new(),
            revision: AtomicU64::new(0),
            notifier: Notifier::new(None),
            calibration: Calibration::new(),
            threads: Mutex::new(Vec::new()),
        })
    }

    /// Dropping the queue while a worker was inside ffprobe used to start a fresh
    /// (uninterruptible, multi-second) complexity probe that Drop then had to wait for.
    #[test]
    fn no_complexity_probe_after_shutdown() {
        if !vidcomp_core::ffmpeg_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("clip.mp4");
        let made = std::process::Command::new(vidcomp_core::ffmpeg_path())
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x240:rate=30:duration=2")
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&clip)
            .status()
            .is_ok_and(|s| s.success());
        assert!(made, "generating the clip failed");
        let settings = Settings {
            smart_probe: true,
            ..Settings::default()
        };
        let (path, key) = normalise(&clip);
        let job = |shutdown| {
            let sh = shared_with(
                Job::new(1, Arc::clone(&path), key.clone()),
                settings.clone(),
                shutdown,
            );
            analyse(&sh, 1);
            complexity_task(&sh, 1);
            sh.lock()
                .job(1)
                .map(|j| (j.analysed, j.probes_pending, j.complexity))
        };
        let (analysed, pending, cx) = job(true).unwrap();
        assert!(analysed);
        assert_eq!((pending, cx), (0, None));
        // The same steps without shutdown do measure it, so the flag is what made the
        // difference above.
        let (_, pending, cx) = job(false).unwrap();
        assert_eq!(pending, 0);
        assert!(cx.is_some());
    }

    fn analysed_job(id: JobId) -> Job {
        let name = format!("C:\\v\\clip{id}.mp4");
        let mut job = Job::new(id, Arc::from(Path::new(&name)), name.to_lowercase());
        job.info = Some(Arc::new(MediaInfo {
            path: name,
            size: 300_000_000,
            duration: 60.0 + id as f64,
            width: 2560,
            height: 1440,
            fps: 60.0,
            fps_frac: "60/1".into(),
            vcodec: "h264".into(),
            pix_fmt: "yuv420p".into(),
            bit_depth: 8,
            rotation: 0,
            gpu_rotatable: false,
            hdr: false,
            color_trc: String::new(),
            color_primaries: String::new(),
            color_space: String::new(),
            variable_fps: false,
            vbitrate: Some(40_000_000),
            audio: Vec::new(),
        }));
        job.analysed = true;
        job.status = JobStatus::Ready;
        job
    }

    fn plan_of(st: &State, id: JobId) -> Option<Arc<Plan>> {
        st.job(id).and_then(|j| j.plan.clone())
    }

    /// The plan `make_plan` gives for the job as it is now.
    fn want(st: &State, id: JobId, s: &Settings) -> Plan {
        let job = st.job(id).unwrap();
        let cx = if s.smart_probe { job.complexity } else { None };
        make_edit_plan(job.info.as_ref().unwrap(), s, cx, job.trim, &job.edit)
    }

    /// The three-step settings change gives the same plans as the locked one, and rows
    /// that changed between the steps keep what the change itself planned.
    #[test]
    fn settings_replan_outside_the_lock() {
        let old = Settings::default();
        let new = Settings {
            target_size: old.target_size * 3.0,
            ..old.clone()
        };
        let sh = shared_with(analysed_job(1), old.clone(), false);
        let mut st = sh.lock();
        st.jobs.extend((2..=6).map(analysed_job));
        for id in 1..=6 {
            st.refresh(id);
        }
        let before: Vec<_> = (1..=6).map(|id| plan_of(&st, id)).collect();
        assert!(st.begin_settings(&old).is_none(), "unchanged settings");

        let mut replan = st.begin_settings(&new).expect("settings changed");
        assert_eq!(st.settings, new, "stored in the first step");
        assert_eq!(replan.items.len(), 6);
        replan.compute();
        // While the lock was released: row 2 was trimmed (and replanned by set_trim), row 3
        // was removed, row 4 joined a run, row 5 got a complexity value.
        let trim = Trim::new(Some(5.0), Some(20.0));
        st.job_mut(2).unwrap().trim = trim;
        st.refresh(2);
        let trimmed = plan_of(&st, 2);
        st.remove_where(|j| j.id == 3);
        st.job_mut(4).unwrap().in_run = true;
        st.job_mut(5).unwrap().complexity = Some(0.02);
        st.refresh(5);
        let measured = plan_of(&st, 5);
        let cut = Edit {
            cuts: vec![Span::new(3.0, 7.0)],
            ..Edit::default()
        };
        st.job_mut(6).unwrap().edit = Arc::new(cut);
        st.refresh(6);
        st.finish_settings(replan);
        assert_eq!(plan_of(&st, 6).unwrap().duration, 62.0);

        for id in [1, 6] {
            assert_eq!(*plan_of(&st, id).unwrap(), want(&st, id, &new), "row {id}");
            assert_ne!(
                plan_of(&st, id),
                before[id as usize - 1],
                "row {id} replanned"
            );
        }
        assert!(Arc::ptr_eq(&plan_of(&st, 2).unwrap(), &trimmed.unwrap()));
        assert_eq!(*plan_of(&st, 2).unwrap(), want(&st, 2, &new));
        assert!(st.job(3).is_none());
        assert_eq!(plan_of(&st, 4), before[3], "run rows keep the run's plan");
        assert!(Arc::ptr_eq(&plan_of(&st, 5).unwrap(), &measured.unwrap()));

        // A newer change makes an older one's plans worthless.
        let mut stale = st.begin_settings(&old).expect("changed back");
        stale.compute();
        let newest = Settings {
            target_size: old.target_size * 5.0,
            ..old.clone()
        };
        let mut fresh = st.begin_settings(&newest).expect("changed again");
        fresh.compute();
        st.finish_settings(fresh);
        st.finish_settings(stale);
        assert_eq!(*plan_of(&st, 1).unwrap(), want(&st, 1, &newest));
    }

    /// Measures how long a snapshot can be kept waiting by a settings change at 5000 rows
    /// (run with `--ignored --nocapture`; the planning itself takes tens of milliseconds).
    #[test]
    #[ignore = "timing measurement"]
    fn snapshot_wait_during_settings_change() {
        let sh = shared_with(analysed_job(1), Settings::default(), false);
        sh.lock().jobs.extend((2..=5000).map(analysed_job));
        let queue = Queue {
            handle: Arc::new(Handle {
                shared: Arc::clone(&sh),
            }),
        };
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (q, flag) = (queue.clone(), Arc::clone(&stop));
        let reader = thread::spawn(move || {
            let mut worst = Duration::ZERO;
            while !flag.load(Ordering::SeqCst) {
                let t0 = Instant::now();
                let rows = q.snapshot();
                worst = worst.max(t0.elapsed());
                drop(rows);
                thread::sleep(Duration::from_micros(200));
            }
            worst
        });
        let mut total = Duration::ZERO;
        for i in 0..20 {
            let s = Settings {
                target_size: 10.0 + f64::from(i),
                ..Settings::default()
            };
            let t0 = Instant::now();
            queue.set_settings(&s);
            total += t0.elapsed();
        }
        stop.store(true, Ordering::SeqCst);
        let worst = reader.join().unwrap();
        println!(
            "5000 rows: set_settings {:.1} ms on average, longest snapshot {:.1} ms",
            total.as_secs_f64() * 50.0,
            worst.as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn relative_paths_are_made_absolute() {
        let (path, key) = normalise(Path::new("some clip.mp4"));
        assert!(path.is_absolute(), "{path:?}");
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(&*path, cwd.join("some clip.mp4"));
        assert_eq!(key, normcase(&cwd.join("some clip.mp4").to_string_lossy()));
    }

    #[test]
    fn queue_is_send_sync_and_clone() {
        fn check<T: Send + Sync + Clone + 'static>() {}
        check::<Queue>();
        check::<WeakQueue>();
        check::<JobView>();
    }
}
