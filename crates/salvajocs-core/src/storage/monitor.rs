//! Watching and cancelling the work of a [`Storage`](super::Storage) from another thread
//! (ADR-0037).

use std::fmt;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustic_core::{
    BytesList, ErrorKind, FileType, Id, Progress, ProgressBars, ProgressType, ReadBackend,
    RepositoryBackends, RusticError, RusticProgress, RusticResult, WriteBackend,
};

/// How often a request being waited for checks whether the work was cancelled.
const CANCEL_INTERVAL: Duration = Duration::from_millis(100);

const RUNNING: u8 = 0;
const CANCELLED: u8 = 1;
const SEALED: u8 = 2;

/// Follows the work of the [`Storage`](super::Storage) it is given to
/// ([`Storage::watch`](super::Storage::watch)) and can cancel it. Clones share their state.
#[derive(Debug, Clone, Default)]
pub struct Monitor(Arc<Shared>);

#[derive(Debug, Default)]
struct Shared {
    state: AtomicU8,
    work: Mutex<Work>,
}

#[derive(Debug)]
struct Work {
    read: u64,
    total: u64,
    uploading: u64,
    uploaded: u64,
    cleanup: Option<CleanupStep>,
    moved: Instant,
}

impl Default for Work {
    fn default() -> Self {
        Self {
            read: 0,
            total: 0,
            uploading: 0,
            uploaded: 0,
            cleanup: None,
            moved: Instant::now(),
        }
    }
}

/// What a cleanup is doing: one step of forgetting backups and of the prune after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CleanupTask {
    /// Backups are removed, counted one by one.
    Forget,
    /// The data the kept backups use is looked up, counted by backup.
    FindUsed,
    /// The data files are listed, counted by folder; the total stays 0 where the server lists all
    /// at once.
    List,
    /// Data still in use is copied out of files that are mostly unused, counted in bytes.
    Repack,
    /// Files nothing uses any more are deleted, counted one by one.
    Delete,
}

impl CleanupTask {
    /// The step rustic names `prefix`, if it is worth telling.
    fn of(prefix: &str) -> Option<Self> {
        Some(match prefix {
            "removing snapshots..." => Self::Forget,
            "finding used blobs..." => Self::FindUsed,
            "getting packs from repository..." => Self::List,
            "repacking..." => Self::Repack,
            "removing old index files..."
            | "removing old data packs..."
            | "removing old tree packs..." => Self::Delete,
            _ => return None,
        })
    }
}

/// How far a [`CleanupTask`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CleanupStep {
    /// What is done.
    pub task: CleanupTask,
    /// How much of it is done.
    pub done: u64,
    /// How much there is to do; 0 while that is not known.
    pub total: u64,
}

impl CleanupStep {
    /// A step that did `done` of `total`.
    pub fn new(task: CleanupTask, done: u64, total: u64) -> Self {
        Self { task, done, total }
    }
}

/// What the work a [`Monitor`] follows is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Activity {
    /// The bytes of the game being stored that were read so far, which its upload trails.
    pub read: u64,
    /// The bytes of the game being stored; 0 until they are counted.
    pub total: u64,
    /// The bytes of the uploads the repository has not confirmed yet.
    pub uploading: u64,
    /// The bytes of the uploads the repository confirmed for the game being stored.
    pub uploaded: u64,
    /// The step of the cleanup that runs, if one does.
    pub cleanup: Option<CleanupStep>,
    /// How long ago the work last moved on.
    pub idle: Duration,
}

impl Activity {
    /// An activity of these figures, with nothing uploaded yet.
    pub fn new(read: u64, total: u64, uploading: u64, idle: Duration) -> Self {
        Self {
            read,
            total,
            uploading,
            uploaded: 0,
            cleanup: None,
            idle,
        }
    }
}

impl Monitor {
    /// Cancels the work: requests fail from now on, and a read or data upload being waited for
    /// is given up. A snapshot being written is still waited for, so it is never lost track of.
    /// Does nothing after [`Monitor::seal`].
    pub fn cancel(&self) {
        let _ =
            (self.0.state).compare_exchange(RUNNING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// Whether the work was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.0.state.load(Ordering::SeqCst) == CANCELLED
    }

    /// Makes the work impossible to cancel from now on. Returns `false`, and changes nothing,
    /// when it already was cancelled.
    pub fn seal(&self) -> bool {
        (self.0.state)
            .compare_exchange(RUNNING, SEALED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
            || !self.is_cancelled()
    }

    /// What the work is doing now.
    pub fn activity(&self) -> Activity {
        let work = self.work();
        Activity {
            read: work.read,
            total: work.total,
            uploading: work.uploading,
            uploaded: work.uploaded,
            cleanup: work.cleanup,
            idle: work.moved.elapsed(),
        }
    }

    /// Notes that the work moved on.
    pub(crate) fn moved(&self) {
        self.work().moved = Instant::now();
    }

    /// Starts counting the bytes of another game.
    pub(crate) fn next_game(&self) {
        let mut work = self.work();
        (work.read, work.total, work.uploaded) = (0, 0, 0);
        work.moved = Instant::now();
    }

    /// Changes the running step of the cleanup, if there is one.
    fn step(&self, change: impl FnOnce(&mut CleanupStep)) {
        let mut work = self.work();
        if let Some(step) = &mut work.cleanup {
            change(step);
        }
        work.moved = Instant::now();
    }

    fn work(&self) -> MutexGuard<'_, Work> {
        self.0.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `request`, which sends `upload` bytes. One that may be `abandoned` runs on its own
    /// thread, left behind when the work is cancelled: rustic cannot interrupt a request, and one
    /// the server never answers takes minutes to time out.
    fn run<T: Send + 'static>(
        &self,
        upload: u64,
        abandoned: bool,
        request: impl FnOnce() -> RusticResult<T> + Send + 'static,
    ) -> RusticResult<T> {
        if self.is_cancelled() {
            return Err(cancelled());
        }
        {
            let mut work = self.work();
            work.uploading += upload;
            work.moved = Instant::now();
        }
        let result = if abandoned {
            self.wait_for(request)
        } else {
            request()
        };
        let mut work = self.work();
        work.uploading -= upload;
        if result.is_ok() {
            work.uploaded += upload;
        }
        work.moved = Instant::now();
        result
    }

    fn wait_for<T: Send + 'static>(
        &self,
        request: impl FnOnce() -> RusticResult<T> + Send + 'static,
    ) -> RusticResult<T> {
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            // Nobody listens any more once the work was cancelled.
            let _ = sender.send(request());
        });
        loop {
            match receiver.recv_timeout(CANCEL_INTERVAL) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if self.is_cancelled() => return Err(cancelled()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => match worker.join() {
                    Err(panic) => std::panic::resume_unwind(panic),
                    Ok(()) => unreachable!("the request sends its result before it ends"),
                },
            }
        }
    }
}

fn cancelled() -> Box<RusticError> {
    RusticError::new(ErrorKind::Other, "The work was cancelled.")
}

/// The [`Monitor`] a `Storage` reports to now, shared with its backend and progress bars.
#[derive(Debug, Clone, Default)]
pub(super) struct Watch(Arc<Mutex<Option<Monitor>>>);

impl Watch {
    pub(super) fn set(&self, monitor: Option<Monitor>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = monitor;
    }

    pub(super) fn get(&self) -> Option<Monitor> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sets how much the running step of the cleanup has to do.
    pub(super) fn step_length(&self, total: u64) {
        if let Some(monitor) = self.get() {
            monitor.step(|step| step.total = total);
        }
    }

    /// Notes that the running step of the cleanup did `inc` more.
    pub(super) fn step_inc(&self, inc: u64) {
        if let Some(monitor) = self.get() {
            monitor.step(|step| step.done += inc);
        }
    }

    /// `backends` with every request reported to this watch.
    pub(super) fn backends(&self, backends: &RepositoryBackends) -> RepositoryBackends {
        let watched = |inner| -> Arc<dyn WriteBackend> {
            Arc::new(Watched {
                inner,
                watch: self.clone(),
            })
        };
        RepositoryBackends::new(
            watched(backends.repository()),
            backends.repo_hot().map(watched),
        )
    }

    fn run<T: Send + 'static>(
        &self,
        upload: u64,
        abandoned: bool,
        request: impl FnOnce() -> RusticResult<T> + Send + 'static,
    ) -> RusticResult<T> {
        match self.get() {
            Some(monitor) => monitor.run(upload, abandoned, request),
            None => request(),
        }
    }
}

impl ProgressBars for Watch {
    fn progress(&self, progress_type: ProgressType, prefix: &str) -> Progress {
        let Some(monitor) = self.get() else {
            return Progress::hidden();
        };
        if let Some(task) = CleanupTask::of(prefix) {
            monitor.work().cleanup = Some(CleanupStep::new(task, 0, 0));
            return Progress::new(Step(monitor));
        }
        match progress_type {
            ProgressType::Bytes => Progress::new(Bytes(monitor)),
            _ => Progress::hidden(),
        }
    }
}

/// Counts a step of the cleanup into a [`Monitor`].
#[derive(Debug)]
struct Step(Monitor);

impl RusticProgress for Step {
    fn is_hidden(&self) -> bool {
        false
    }

    fn set_length(&self, len: u64) {
        self.0.step(|step| step.total = len);
    }

    fn set_title(&self, _title: &str) {}

    fn inc(&self, inc: u64) {
        self.0.step(|step| step.done += inc);
    }

    fn finish(&self) {
        self.0.work().cleanup = None;
    }
}

/// Counts the bytes rustic reports into a [`Monitor`].
#[derive(Debug)]
struct Bytes(Monitor);

impl RusticProgress for Bytes {
    fn is_hidden(&self) -> bool {
        false
    }

    fn set_length(&self, len: u64) {
        self.0.work().total = len;
    }

    fn set_title(&self, _title: &str) {}

    fn inc(&self, inc: u64) {
        let mut work = self.0.work();
        work.read += inc;
        work.moved = Instant::now();
    }

    fn finish(&self) {}
}

/// A backend whose requests a [`Watch`] follows.
struct Watched {
    inner: Arc<dyn WriteBackend>,
    watch: Watch,
}

impl fmt::Debug for Watched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl ReadBackend for Watched {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        let inner = self.inner.clone();
        self.watch.run(0, true, move || inner.list_with_size(tpe))
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        let inner = self.inner.clone();
        self.watch.run(0, true, move || inner.list(tpe))
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<bytes::Bytes> {
        let (inner, id) = (self.inner.clone(), *id);
        self.watch.run(0, true, move || inner.read_full(tpe, &id))
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<bytes::Bytes> {
        let (inner, id) = (self.inner.clone(), *id);
        self.watch.run(0, true, move || {
            inner.read_partial(tpe, &id, cacheable, offset, length)
        })
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        let (inner, id) = (self.inner.clone(), *id);
        self.watch.run(0, true, move || inner.warm_up(tpe, &id))
    }
}

impl WriteBackend for Watched {
    fn create(&self) -> RusticResult<()> {
        self.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        let (inner, id) = (self.inner.clone(), *id);
        let size = content.size() as u64;
        // Only a pack is harmless when it lands after all: nothing refers to it, and a prune
        // removes it.
        self.watch.run(size, tpe == FileType::Pack, move || {
            inner.write_bytes(tpe, &id, cacheable, content)
        })
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        let (inner, id) = (self.inner.clone(), *id);
        self.watch
            .run(0, false, move || inner.remove(tpe, &id, cacheable))
    }
}

#[cfg(test)]
mod tests;
