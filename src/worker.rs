//! The git worker threads: one refreshes snapshots and schedules fetches
//! and write actions, another loads details, so that opening a diff never
//! waits on a refresh.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::activity::{ActivityEvent, ActivityKind, diff_snapshots};
use crate::git::{FetchError, GitBackend, SnapshotOpts};
use crate::model::{DetailData, DetailReq, Snapshot};
use crate::write::{WriteError, WriteOp, WriteOutcome};

pub enum WorkerMsg {
    Refresh,
    Fetch {
        manual: bool,
    },
    FetchDone {
        manual: bool,
        result: Result<(), FetchError>,
    },
    Detail(DetailReq),
    /// Runs a write action once no fetch or other write is running. Boxed,
    /// as a push plan would make every message large.
    Write(Box<WriteOp>),
    WriteDone(Box<(WriteOp, Result<WriteOutcome, WriteError>)>),
    Shutdown,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FetchStatus {
    pub running: bool,
    pub last_error: Option<FetchError>,
    pub failures: u32,
    /// Whether the fetch timer is on.
    pub enabled: bool,
}

pub enum UiMsg {
    Input(crossterm::event::Event),
    Snapshot {
        snap: Arc<Snapshot>,
        events: Vec<ActivityEvent>,
        changed: Vec<String>,
    },
    RefreshError(String),
    Fetch(FetchStatus),
    Detail(DetailReq, Result<DetailData, String>),
    /// A write action finished; a refresh follows.
    Write(WriteOp, Result<WriteOutcome, WriteError>),
    Live(ActivityEvent),
    /// SIGTSTP from outside.
    Suspend,
    /// SIGHUP, SIGTERM or SIGINT: the terminal is gone or gitst was asked
    /// to stop.
    Quit,
    /// Something outside changed; look again.
    Wake,
    /// `config.toml` changed: its leak keys are read again.
    ConfigChanged,
}

#[derive(Clone, Copy, Debug)]
pub struct WorkerConfig {
    pub opts: SnapshotOpts,
    pub interval: Duration,
    pub prune: bool,
}

/// Longest delay between timed fetches, however many have failed.
const MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a write action may run before it is stopped: two minutes for
/// those that talk to a remote, 30 seconds for the rest.
fn write_timeout(op: &WriteOp) -> Duration {
    match op {
        WriteOp::PreparePush | WriteOp::Push(_) | WriteOp::Pull => Duration::from_secs(120),
        _ => Duration::from_secs(30),
    }
}

/// Delay before the next timed fetch after `failures` consecutive failures:
/// the interval doubles twice, then jumps to the cap (5 → 10 → 20 → 60 min).
pub fn backoff(interval: Duration, failures: u32) -> Duration {
    let cap = MAX_BACKOFF.max(interval);
    match failures {
        0..=2 => interval.saturating_mul(1 << failures).min(cap),
        _ => cap,
    }
}

/// A fetch or write in flight, shared with the handle so that shutdown can
/// stop it even while the worker thread is busy.
#[derive(Default)]
struct Slot {
    cancel: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Slot {
    /// Cancels the job, keeps another from starting, and waits for it.
    fn stop(&self) {
        let thread = {
            let mut slot = self.thread();
            self.cancel.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(t) = thread {
            let _ = t.join();
        }
    }

    fn thread(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The running worker: its inbox, and the means to stop it. Dropping it
/// shuts the worker down.
pub struct WorkerHandle {
    tx: Sender<WorkerMsg>,
    /// The detail thread's inbox; `None` stops it.
    details: Sender<Option<DetailReq>>,
    fetch: Arc<Slot>,
    write: Arc<Slot>,
    backend: Arc<dyn GitBackend>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerHandle {
    pub fn send(&self, msg: WorkerMsg) -> Result<(), SendError<WorkerMsg>> {
        match msg {
            WorkerMsg::Detail(req) => self
                .details
                .send(Some(req.clone()))
                .map_err(|_| SendError(WorkerMsg::Detail(req))),
            msg => self.tx.send(msg),
        }
    }

    /// A second sender to the worker's inbox.
    pub fn sender(&self) -> Sender<WorkerMsg> {
        self.tx.clone()
    }

    /// Stops the worker and waits for it, and for any running fetch or
    /// write, to exit. Git runs in its own process group or session, so
    /// nothing else would stop it: a fetch left running can hold ref locks
    /// long after gitst is gone, and a status can keep a hook running.
    pub fn shutdown(&self) {
        let _ = self.tx.send(WorkerMsg::Shutdown);
        let _ = self.details.send(None);
        self.backend.stop();
        self.fetch.stop();
        self.write.stop();
        let threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for t in threads {
            let _ = t.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// When a timer of `delay` goes off, or `None` if that is beyond what an
/// `Instant` can hold (an interval of centuries means never).
fn due_in(delay: Duration) -> Option<Instant> {
    Instant::now().checked_add(delay)
}

/// Answers detail requests until a `None`. Requests that queued up while
/// one ran are each answered, the same one only once.
fn serve_details(backend: Arc<dyn GitBackend>, rx: Receiver<Option<DetailReq>>, ui: Sender<UiMsg>) {
    while let Ok(Some(first)) = rx.recv() {
        let mut reqs = vec![first];
        while let Ok(next) = rx.try_recv() {
            let Some(req) = next else { return };
            if !reqs.contains(&req) {
                reqs.push(req);
            }
        }
        for req in reqs {
            let data = backend.detail(&req).map_err(|e| e.message);
            if ui.send(UiMsg::Detail(req, data)).is_err() {
                return;
            }
        }
    }
}

/// Starts the worker threads.
pub fn spawn(backend: Arc<dyn GitBackend>, cfg: WorkerConfig, ui: Sender<UiMsg>) -> WorkerHandle {
    let (tx, rx) = mpsc::channel();
    let inbox = tx.clone();
    let (details, details_rx) = mpsc::channel();
    let detail_thread = {
        let (backend, ui) = (backend.clone(), ui.clone());
        std::thread::Builder::new()
            .name("gitst-details".into())
            .spawn(move || serve_details(backend, details_rx, ui))
            .expect("spawn detail thread")
    };
    let worker_details = details.clone();
    let fetch_slot = Arc::new(Slot::default());
    let write_slot = Arc::new(Slot::default());
    let (worker_fetch, worker_write) = (fetch_slot.clone(), write_slot.clone());
    let handle_backend = backend.clone();
    let thread = std::thread::Builder::new()
        .name("gitst-worker".into())
        .spawn(move || {
            let fetch = FetchStatus {
                enabled: !cfg.interval.is_zero(),
                ..FetchStatus::default()
            };
            Worker {
                backend,
                cfg,
                ui,
                inbox,
                details: worker_details,
                fetch_slot: worker_fetch,
                write_slot: worker_write,
                prev: None,
                fetch,
                next_fetch: None,
                fetch_queued: None,
                manual_pending: false,
                writing: false,
                writes: VecDeque::new(),
            }
            .run(rx)
        })
        .expect("spawn worker thread");
    WorkerHandle {
        tx,
        details,
        fetch: fetch_slot,
        write: write_slot,
        backend: handle_backend,
        threads: Mutex::new(vec![thread, detail_thread]),
    }
}

struct Worker {
    backend: Arc<dyn GitBackend>,
    cfg: WorkerConfig,
    ui: Sender<UiMsg>,
    inbox: Sender<WorkerMsg>,
    /// For a detail request that came through `WorkerHandle::sender`.
    details: Sender<Option<DetailReq>>,
    fetch_slot: Arc<Slot>,
    write_slot: Arc<Slot>,
    prev: Option<Arc<Snapshot>>,
    fetch: FetchStatus,
    next_fetch: Option<Instant>,
    /// A fetch to run once the running fetch or write is done, and whether
    /// it was asked for: a manual fetch asked for during a fetch, or any
    /// fetch that came due or was asked for during a write.
    fetch_queued: Option<bool>,
    /// A manual fetch succeeded and the next refresh should say whether it changed anything.
    manual_pending: bool,
    /// A write action is running.
    writing: bool,
    /// Write actions waiting for the running fetch or write.
    writes: VecDeque<WriteOp>,
}

impl Worker {
    fn run(mut self, rx: Receiver<WorkerMsg>) {
        self.refresh();
        loop {
            let first = match self.next_fetch {
                Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => WorkerMsg::Fetch { manual: false },
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(m) => m,
                    Err(_) => return,
                },
            };
            let mut refresh = false;
            for msg in std::iter::once(first).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                match msg {
                    WorkerMsg::Refresh => refresh = true,
                    WorkerMsg::Fetch { manual } => self.start_fetch(manual),
                    WorkerMsg::FetchDone { manual, result } => {
                        self.finish_fetch(manual, result);
                        self.start_next();
                        refresh = true;
                    }
                    WorkerMsg::Write(op) => {
                        self.writes.push_back(*op);
                        self.start_next();
                    }
                    WorkerMsg::WriteDone(done) => {
                        self.writing = false;
                        let (op, result) = *done;
                        let _ = self.ui.send(UiMsg::Write(op, result));
                        self.start_next();
                        refresh = true;
                    }
                    WorkerMsg::Detail(req) => {
                        let _ = self.details.send(Some(req));
                    }
                    WorkerMsg::Shutdown => return,
                }
            }
            if refresh {
                self.refresh();
            }
        }
    }

    fn refresh(&mut self) {
        match self.backend.snapshot(&self.cfg.opts) {
            Ok(snap) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                let (events, changed) = match &self.prev {
                    Some(prev) => {
                        let root = &self.backend.repo().root;
                        let gone = |p: &str| std::fs::symlink_metadata(root.join(p)).is_err();
                        diff_snapshots(prev, &snap, now, &gone)
                    }
                    None => (Vec::new(), Vec::new()),
                };
                if std::mem::take(&mut self.manual_pending)
                    && self.prev.as_ref().is_some_and(|p| p.reflog == snap.reflog)
                {
                    let text = "fetch · up to date".to_string();
                    let _ = self.ui.send(UiMsg::Live(ActivityEvent {
                        time: now,
                        kind: ActivityKind::Fetch,
                        text,
                        rev: None,
                        path: None,
                    }));
                }
                self.arm_fetch_timer(&snap);
                let snap = Arc::new(snap);
                self.prev = Some(snap.clone());
                let _ = self.ui.send(UiMsg::Snapshot {
                    snap,
                    events,
                    changed,
                });
            }
            Err(e) => {
                let _ = self.ui.send(UiMsg::RefreshError(e.message));
            }
        }
    }

    /// Sets the fetch timer if it is off while it should be on: at startup,
    /// and when a remote appears after a stretch without one. The fetch is
    /// due one interval after the last fetch (by anyone), or immediately if
    /// that is already past. After a fetch, `finish_fetch` sets the timer.
    fn arm_fetch_timer(&mut self, snap: &Snapshot) {
        if self.next_fetch.is_some()
            || self.fetch.running
            || self.writing
            || self.cfg.interval.is_zero()
            || !snap.has_remote
        {
            return;
        }
        let since = snap
            .last_fetch
            .and_then(|t| t.elapsed().ok())
            .unwrap_or(Duration::MAX);
        self.next_fetch = due_in(self.cfg.interval.saturating_sub(since));
    }

    /// Starts what waited for the fetch or write that just finished: a
    /// write first, since someone is waiting on it, then a queued fetch.
    fn start_next(&mut self) {
        if self.fetch.running || self.writing {
            return;
        }
        if let Some(op) = self.writes.pop_front() {
            self.start_write(op);
        } else if let Some(manual) = self.fetch_queued.take() {
            self.start_fetch(manual);
        }
    }

    fn start_write(&mut self, op: WriteOp) {
        // Holding the slot keeps shutdown from missing a write that starts
        // while it runs.
        let mut thread = self.write_slot.thread();
        if self.write_slot.cancel.load(Ordering::SeqCst) {
            return;
        }
        self.writing = true;
        let backend = self.backend.clone();
        let inbox = self.inbox.clone();
        let slot = self.write_slot.clone();
        *thread = Some(std::thread::spawn(move || {
            let result = backend.write(&op, write_timeout(&op), &slot.cancel);
            let _ = inbox.send(WorkerMsg::WriteDone(Box::new((op, result))));
        }));
    }

    fn start_fetch(&mut self, manual: bool) {
        if self.writing {
            // A write and a fetch never overlap; this one runs after it.
            self.fetch_queued = Some(manual || self.fetch_queued == Some(true));
            self.next_fetch = None;
            return;
        }
        if self.fetch.running {
            // A manual fetch should see the remote as it is now, which the
            // running one may have read before a push.
            if manual {
                self.fetch_queued = Some(true);
            }
            return;
        }
        if !self.prev.as_ref().is_some_and(|p| p.has_remote) {
            // `arm_fetch_timer` sets it again once a remote appears.
            self.next_fetch = None;
            return;
        }
        // Holding the slot keeps shutdown from missing a fetch that starts
        // while it runs.
        let mut thread = self.fetch_slot.thread();
        if self.fetch_slot.cancel.load(Ordering::SeqCst) {
            return;
        }
        self.fetch.running = true;
        self.next_fetch = None;
        let _ = self.ui.send(UiMsg::Fetch(self.fetch.clone()));
        let backend = self.backend.clone();
        let inbox = self.inbox.clone();
        let slot = self.fetch_slot.clone();
        let prune = self.cfg.prune;
        *thread = Some(std::thread::spawn(move || {
            let result = backend.fetch(prune, FETCH_TIMEOUT, &slot.cancel);
            let _ = inbox.send(WorkerMsg::FetchDone { manual, result });
        }));
    }

    fn finish_fetch(&mut self, manual: bool, result: Result<(), FetchError>) {
        self.fetch.running = false;
        match result {
            Ok(()) => {
                self.fetch.failures = 0;
                self.fetch.last_error = None;
                self.manual_pending = manual;
            }
            Err(e) => {
                self.fetch.failures += 1;
                self.fetch.last_error = Some(e);
            }
        }
        if !self.cfg.interval.is_zero() {
            self.next_fetch = due_in(backoff(self.cfg.interval, self.fetch.failures));
        }
        let _ = self.ui.send(UiMsg::Fetch(self.fetch.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{GitError, Repo};
    use crate::model::DetailData;
    use crate::write::{WriteError, WriteOp, WriteOutcome};

    /// A backend whose remote comes and goes, and whose fetches report
    /// when they start and wait to be released.
    struct Fake {
        repo: Repo,
        has_remote: AtomicBool,
        last_fetch: Option<SystemTime>,
        started: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
        /// While set, a snapshot waits for `unhold`.
        hold: AtomicBool,
        unhold: Mutex<Receiver<()>>,
        write_started: Mutex<Sender<()>>,
        write_release: Mutex<Receiver<()>>,
    }

    impl GitBackend for Fake {
        fn repo(&self) -> &Repo {
            &self.repo
        }
        fn snapshot(&self, _: &SnapshotOpts) -> Result<Snapshot, GitError> {
            if self.hold.load(Ordering::SeqCst) {
                let _ = self
                    .unhold
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            }
            Ok(Snapshot {
                has_remote: self.has_remote.load(Ordering::SeqCst),
                last_fetch: self.last_fetch,
                ..Snapshot::default()
            })
        }
        fn detail(&self, _: &DetailReq) -> Result<DetailData, GitError> {
            Err(GitError::new("none"))
        }
        fn fetch(&self, _: bool, _: Duration, _: &AtomicBool) -> Result<(), FetchError> {
            let _ = self.started.lock().unwrap().send(());
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            Ok(())
        }
        fn write(
            &self,
            _: &WriteOp,
            _: Duration,
            _: &AtomicBool,
        ) -> Result<WriteOutcome, WriteError> {
            let _ = self.write_started.lock().unwrap().send(());
            let _ = self
                .write_release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            Ok(WriteOutcome::Done {
                summary: "staged all".into(),
                warning: None,
            })
        }
    }

    struct Harness {
        fake: Arc<Fake>,
        worker: WorkerHandle,
        ui: Receiver<UiMsg>,
        started: Receiver<()>,
        release: Sender<()>,
        unhold: Sender<()>,
        write_started: Receiver<()>,
        write_release: Sender<()>,
    }

    fn harness(interval: Duration, last_fetch: Option<SystemTime>) -> Harness {
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (unhold, unhold_rx) = mpsc::channel();
        let (write_started_tx, write_started) = mpsc::channel();
        let (write_release, write_release_rx) = mpsc::channel();
        let fake = Arc::new(Fake {
            repo: Repo {
                root: "/r".into(),
                git_dir: "/r/.git".into(),
                common_dir: "/r/.git".into(),
            },
            has_remote: AtomicBool::new(true),
            last_fetch,
            started: Mutex::new(started_tx),
            release: Mutex::new(release_rx),
            hold: AtomicBool::new(false),
            unhold: Mutex::new(unhold_rx),
            write_started: Mutex::new(write_started_tx),
            write_release: Mutex::new(write_release_rx),
        });
        let (ui_tx, ui) = mpsc::channel();
        let cfg = WorkerConfig {
            opts: SnapshotOpts {
                max_changes: 10,
                numstat_max_files: 10,
                commits: 10,
            },
            interval,
            prune: false,
        };
        let worker = spawn(fake.clone(), cfg, ui_tx);
        let h = Harness {
            fake,
            worker,
            ui,
            started,
            release,
            unhold,
            write_started,
            write_release,
        };
        h.next_snapshot();
        h
    }

    impl Harness {
        fn next_snapshot(&self) -> Arc<Snapshot> {
            loop {
                match self.ui.recv_timeout(Duration::from_secs(5)) {
                    Ok(UiMsg::Snapshot { snap, .. }) => return snap,
                    Ok(_) => {}
                    Err(e) => panic!("no snapshot: {e}"),
                }
            }
        }

        fn fetch_starts(&self, within: Duration) -> bool {
            self.started.recv_timeout(within).is_ok()
        }

        fn write_starts(&self, within: Duration) -> bool {
            self.write_started.recv_timeout(within).is_ok()
        }
    }

    #[test]
    fn write_waits_for_running_fetch() {
        let h = harness(Duration::ZERO, None);
        h.worker.send(WorkerMsg::Fetch { manual: true }).unwrap();
        assert!(h.fetch_starts(Duration::from_secs(5)));
        h.worker
            .send(WorkerMsg::Write(Box::new(WriteOp::StageAll)))
            .unwrap();
        assert!(
            !h.write_starts(Duration::from_millis(300)),
            "write overlapped the fetch"
        );
        h.release.send(()).unwrap();
        assert!(
            h.write_starts(Duration::from_secs(5)),
            "held write never ran"
        );
        h.write_release.send(()).unwrap();
    }

    #[test]
    fn fetch_waits_for_running_write() {
        let h = harness(Duration::ZERO, None);
        h.worker
            .send(WorkerMsg::Write(Box::new(WriteOp::StageAll)))
            .unwrap();
        assert!(h.write_starts(Duration::from_secs(5)));
        h.worker.send(WorkerMsg::Fetch { manual: true }).unwrap();
        assert!(
            !h.fetch_starts(Duration::from_millis(300)),
            "fetch overlapped the write"
        );
        h.write_release.send(()).unwrap();
        assert!(
            h.fetch_starts(Duration::from_secs(5)),
            "held fetch never ran"
        );
        h.release.send(()).unwrap();
    }

    #[test]
    fn timed_fetch_due_during_a_write_runs_after_it() {
        let interval = Duration::from_millis(200);
        let h = harness(interval, Some(SystemTime::now()));
        h.worker
            .send(WorkerMsg::Write(Box::new(WriteOp::StageAll)))
            .unwrap();
        assert!(h.write_starts(Duration::from_secs(5)));
        assert!(
            !h.fetch_starts(interval * 3),
            "timed fetch overlapped the write"
        );
        h.write_release.send(()).unwrap();
        assert!(
            h.fetch_starts(Duration::from_secs(5)),
            "timed fetch never ran"
        );
        for _ in 0..4 {
            h.release.send(()).unwrap();
        }
    }

    #[test]
    fn write_done_refreshes_and_reports() {
        let h = harness(Duration::ZERO, None);
        h.write_release.send(()).unwrap();
        h.worker
            .send(WorkerMsg::Write(Box::new(WriteOp::StageAll)))
            .unwrap();
        let reported = loop {
            match h.ui.recv_timeout(Duration::from_secs(5)) {
                Ok(UiMsg::Write(op, result)) => break (op, result),
                Ok(UiMsg::Snapshot { .. }) => panic!("refreshed before reporting"),
                Ok(_) => {}
                Err(e) => panic!("no write result: {e}"),
            }
        };
        assert_eq!(reported.0, WriteOp::StageAll);
        assert!(matches!(reported.1, Ok(WriteOutcome::Done { .. })));
        h.next_snapshot();
    }

    #[test]
    fn write_timeouts() {
        let plan = crate::write::PushPlan {
            local: "main".into(),
            remote: "origin".into(),
            branch: "main".into(),
            oid: "a".into(),
            count: 1,
            set_upstream: false,
            creates_branch: false,
            findings: Vec::new(),
            coverage: crate::write::Coverage::Full,
            outgoing: Default::default(),
        };
        let long = Duration::from_secs(120);
        assert_eq!(write_timeout(&WriteOp::PreparePush), long);
        assert_eq!(write_timeout(&WriteOp::Push(plan)), long);
        assert_eq!(write_timeout(&WriteOp::Pull), long);
        assert_eq!(write_timeout(&WriteOp::StageAll), Duration::from_secs(30));
    }

    #[test]
    fn huge_interval_does_not_overflow_the_timer() {
        let h = harness(Duration::from_secs(u64::MAX), Some(SystemTime::now()));
        h.worker.send(WorkerMsg::Refresh).unwrap();
        h.next_snapshot();
        assert!(!h.fetch_starts(Duration::from_millis(200)));
    }

    #[test]
    fn manual_fetch_during_a_fetch_runs_after_it() {
        let h = harness(Duration::ZERO, None);
        h.worker.send(WorkerMsg::Fetch { manual: true }).unwrap();
        assert!(h.fetch_starts(Duration::from_secs(5)));
        h.worker.send(WorkerMsg::Fetch { manual: true }).unwrap();
        h.worker.send(WorkerMsg::Fetch { manual: true }).unwrap();
        h.release.send(()).unwrap();
        assert!(
            h.fetch_starts(Duration::from_secs(5)),
            "queued fetch never ran"
        );
        h.release.send(()).unwrap();
        assert!(
            !h.fetch_starts(Duration::from_millis(300)),
            "presses during one fetch queue one more, not one each"
        );
    }

    #[test]
    fn timed_fetch_resumes_when_a_remote_returns() {
        let interval = Duration::from_millis(300);
        let h = harness(interval, Some(SystemTime::now()));
        for _ in 0..4 {
            h.release.send(()).unwrap();
        }
        // The remote goes away before the first timed fetch is due.
        h.fake.has_remote.store(false, Ordering::SeqCst);
        h.worker.send(WorkerMsg::Refresh).unwrap();
        h.next_snapshot();
        assert!(!h.fetch_starts(interval * 2));
        h.fake.has_remote.store(true, Ordering::SeqCst);
        h.worker.send(WorkerMsg::Refresh).unwrap();
        assert!(
            h.fetch_starts(Duration::from_secs(3)),
            "timer never resumed"
        );
    }

    #[test]
    fn a_detail_does_not_wait_for_a_slow_refresh() {
        let h = harness(Duration::ZERO, None);
        h.fake.hold.store(true, Ordering::SeqCst);
        h.worker.send(WorkerMsg::Refresh).unwrap();
        // Give the refresh time to start and block.
        std::thread::sleep(Duration::from_millis(100));
        let req = DetailReq::Commit { rev: "HEAD".into() };
        h.worker.send(WorkerMsg::Detail(req.clone())).unwrap();
        let got = loop {
            match h.ui.recv_timeout(Duration::from_secs(2)) {
                Ok(UiMsg::Detail(r, _)) => break r,
                Ok(_) => {}
                Err(e) => panic!("no detail while the refresh ran: {e}"),
            }
        };
        assert_eq!(got, req);
        h.fake.hold.store(false, Ordering::SeqCst);
        h.unhold.send(()).unwrap();
        h.next_snapshot();
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let m = Duration::from_secs(60);
        assert_eq!(backoff(5 * m, 0), 5 * m);
        assert_eq!(backoff(5 * m, 1), 10 * m);
        assert_eq!(backoff(5 * m, 2), 20 * m);
        assert_eq!(backoff(5 * m, 3), 60 * m);
        assert_eq!(backoff(5 * m, 40), 60 * m);
        assert_eq!(backoff(90 * m, 0), 90 * m);
    }
}
