use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};

use rustic_core::{Credentials, LimitOption, PruneOptions, Repository, RepositoryOptions};

use super::*;
use crate::storage::{Compression, RepoLocation, Storage};

/// A backend whose writes say they started, then wait until told to go on, like a server that
/// does not answer.
struct Silent {
    started: Mutex<Sender<()>>,
    answer: Mutex<Receiver<()>>,
}

impl ReadBackend for Silent {
    fn location(&self) -> String {
        "silent".to_owned()
    }

    fn list_with_size(&self, _tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        Ok(Vec::new())
    }

    fn read_full(&self, _tpe: FileType, _id: &Id) -> RusticResult<bytes::Bytes> {
        Ok(bytes::Bytes::new())
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        _offset: u32,
        _length: u32,
    ) -> RusticResult<bytes::Bytes> {
        self.read_full(tpe, id)
    }

    fn warmup_path(&self, _tpe: FileType, _id: &Id) -> String {
        String::new()
    }
}

impl WriteBackend for Silent {
    fn write_bytes(
        &self,
        _tpe: FileType,
        _id: &Id,
        _cacheable: bool,
        _content: BytesList,
    ) -> RusticResult<()> {
        self.started.lock().unwrap().send(()).unwrap();
        let _ = self.answer.lock().unwrap().recv();
        Ok(())
    }

    fn remove(&self, _tpe: FileType, _id: &Id, _cacheable: bool) -> RusticResult<()> {
        Ok(())
    }
}

/// A watched [`Silent`] backend, its monitor, what tells that a write started, and what answers it.
fn silent() -> (Arc<dyn WriteBackend>, Monitor, Receiver<()>, Sender<()>) {
    let (started, has_started) = channel();
    let (answer, answered) = channel();
    let silent = Arc::new(Silent {
        started: Mutex::new(started),
        answer: Mutex::new(answered),
    });
    let (watch, monitor) = (Watch::default(), Monitor::default());
    watch.set(Some(monitor.clone()));
    let backends = watch.backends(&RepositoryBackends::new(silent, None));
    (backends.repository(), monitor, has_started, answer)
}

/// Writes 5 bytes as a file of type `tpe`, off this thread.
fn write(backend: &Arc<dyn WriteBackend>, tpe: FileType) -> thread::JoinHandle<RusticResult<()>> {
    let backend = backend.clone();
    thread::spawn(move || {
        let content = bytes::Bytes::from_static(b"hello").into();
        backend.write_bytes(tpe, &Id::default(), false, content)
    })
}

#[test]
fn cancelling_gives_up_a_data_upload_the_server_never_answers() {
    let (backend, monitor, has_started, _answer) = silent();
    let upload = write(&backend, FileType::Pack);
    has_started.recv().unwrap();
    assert_eq!(monitor.activity().uploading, 5);

    monitor.cancel();

    assert!(upload.join().unwrap().is_err());
    let activity = monitor.activity();
    assert_eq!((activity.uploading, activity.uploaded), (0, 0));
}

#[test]
fn confirmed_uploads_add_up_until_the_next_game() {
    let (backend, monitor, _has_started, answer) = silent();
    for uploaded in [5, 10] {
        answer.send(()).unwrap();
        write(&backend, FileType::Pack).join().unwrap().unwrap();
        let activity = monitor.activity();
        assert_eq!((activity.uploading, activity.uploaded), (0, uploaded));
    }
    monitor.next_game();
    assert_eq!(monitor.activity().uploaded, 0);
}

#[test]
fn a_snapshot_being_written_is_waited_for_after_a_cancel() {
    let (backend, monitor, has_started, answer) = silent();
    let write = write(&backend, FileType::Snapshot);
    has_started.recv().unwrap();

    monitor.cancel();
    thread::sleep(2 * CANCEL_INTERVAL);
    assert!(!write.is_finished());

    answer.send(()).unwrap();
    write.join().unwrap().unwrap();
}

#[test]
fn nothing_reaches_the_backend_after_a_cancel() {
    let (backend, monitor, has_started, _answer) = silent();
    monitor.cancel();
    for tpe in [FileType::Pack, FileType::Snapshot] {
        assert!(write(&backend, tpe).join().unwrap().is_err());
    }
    assert!(backend.list(FileType::Pack).is_err());
    assert!(has_started.try_recv().is_err());
}

#[test]
fn sealed_work_cannot_be_cancelled_and_cancelled_work_cannot_be_sealed() {
    let sealed = Monitor::default();
    assert!(sealed.seal());
    sealed.cancel();
    assert!(!sealed.is_cancelled());
    assert!(sealed.seal());

    let cancelled = Monitor::default();
    cancelled.cancel();
    assert!(!cancelled.seal());
    assert!(cancelled.is_cancelled());
}

/// Keeps the names rustic gives its steps.
#[derive(Debug, Clone, Default)]
struct Names(Arc<Mutex<Vec<String>>>);

impl ProgressBars for Names {
    fn progress(&self, _progress_type: ProgressType, prefix: &str) -> Progress {
        self.0.lock().unwrap().push(prefix.to_owned());
        Progress::hidden()
    }
}

#[test]
fn every_step_of_a_real_cleanup_is_known_by_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("save");
    std::fs::create_dir_all(&src).unwrap();
    let location = RepoLocation::new(
        tmp.path().join("repo").to_str().unwrap().to_owned(),
        BTreeMap::new(),
    );
    let mut storage = Storage::init(&location, "", Compression::Default).unwrap();
    std::fs::write(src.join("kept.sav"), "kept").unwrap();
    std::fs::write(src.join("old.sav"), "old").unwrap();
    let old = storage.backup_dir(&src, "/a", &["a"], "", false).unwrap();
    std::fs::remove_file(src.join("old.sav")).unwrap();
    storage.reindex().unwrap();
    storage.backup_dir(&src, "/a", &["a"], "", false).unwrap();

    let names = Names::default();
    let (backends, _) = location.backends(&Watch::default()).unwrap();
    let repo =
        Repository::new_with_progress(&RepositoryOptions::default(), &backends, names.clone())
            .and_then(|repo| repo.open(&Credentials::password("")))
            .unwrap();
    repo.delete_snapshots(&[old.unwrap().id.parse().unwrap()])
        .unwrap();
    let mut options = PruneOptions::default();
    options.max_repack = LimitOption::Unlimited;
    options.max_unused = LimitOption::Size(Default::default());
    options.keep_delete = Default::default();
    // The first prune marks the old packs, the second deletes them.
    for _ in 0..2 {
        let plan = repo.prune_plan(&options).unwrap();
        repo.prune(&options, plan).unwrap();
        // rustic counts the age of a mark in whole seconds.
        thread::sleep(Duration::from_millis(1100));
    }

    let names = names.0.lock().unwrap();
    for (name, task) in [
        ("removing snapshots...", CleanupTask::Forget),
        ("finding used blobs...", CleanupTask::FindUsed),
        ("getting packs from repository...", CleanupTask::List),
        ("repacking...", CleanupTask::Repack),
        ("removing old index files...", CleanupTask::Delete),
        ("removing old data packs...", CleanupTask::Delete),
        ("removing old tree packs...", CleanupTask::Delete),
    ] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
        assert_eq!(CleanupTask::of(name), Some(task));
    }
}
