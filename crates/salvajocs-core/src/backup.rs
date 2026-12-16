//! Stages each game into a mirror directory and backs it up as one snapshot (ADR-0004,
//! ADR-0010).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::changes;

use crate::fsutil::remove_if_exists;
use crate::layout::{
    FILES_DIR, FileHash, HASHES_FILE, HASHES_FORMAT, Hashes, META_FILE, REGISTRY_FILE,
    SNAPSHOT_FORMAT, SnapshotMeta, target_path,
};
#[cfg(windows)]
use crate::registry::windows::WindowsRegistryError;
use crate::registry::wine::RegFile;
use crate::registry::{RegistryError, RegistryExport};
use crate::scan::{GameScan, RegistrySource};
use crate::slug::slug;
use crate::storage::{Monitor, SnapshotInfo, Storage, StorageError};
use crate::sync::{self, Bases, Saves, State};

/// Errors from staging or backing up one game.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BackupError {
    /// A save file could not be read or the staging mirror could not be written.
    #[error("I/O failed on {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A found file's tail is not a plain relative path, so it would leave the staging dir.
    #[error("unsafe file tail: {0}")]
    UnsafeTail(String),
    /// The staged `salvajocs.json` cannot be parsed.
    #[error("cannot parse the staged {path}")]
    Meta {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    /// The `user.reg` the scan found the game's keys in cannot be parsed or exported.
    #[error("cannot export the registry from {path}")]
    WineRegistry {
        path: PathBuf,
        #[source]
        source: RegistryError,
    },
    /// The live Windows registry cannot be exported.
    #[cfg(windows)]
    #[error("cannot export the Windows registry")]
    WindowsRegistry(#[from] WindowsRegistryError),
    /// The scan recorded the live Windows registry as the source, but this is not Windows.
    #[cfg(not(windows))]
    #[error("the Windows registry is not available on this OS")]
    NoWindowsRegistry,
    /// The repository failed.
    #[error("repository error")]
    Storage(#[from] StorageError),
    /// The [`Monitor`] of the repository cancelled the backup while the game was staged.
    #[error("the backup was cancelled")]
    Cancelled,
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> BackupError + '_ {
    move |source| BackupError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Syncs `stage_dir` with `game` and `registry` (ADR-0004): each found file is copied to
/// `files/<Base>/<tail>` when its size or mtime differs, and gets the source's mtime. Staged
/// files no longer found, or deleted since the scan, are removed with the directories they
/// leave empty. `salvajocs.json`, which records `game.prefix_origin` (ADR-0023),
/// and `registry.json` are written only when their bytes change; an empty `registry` means no
/// `registry.json`.
///
/// When `game.unreadable` is not empty nothing is removed, `registry.json` included, and the
/// roots already in `salvajocs.json` are kept after the scan's, as is its prefix when the scan
/// found none: a read error must not drop saves from the next snapshot or from a restore. The
/// found files are only read.
///
/// Last, `hashes.json` lists the SHA-256 of every other staged file (ADR-0018), also written
/// only when its bytes change; the list is returned. A copied file is hashed as it is copied;
/// another keeps its entry of the previous list while its size and mtime match, and is read
/// otherwise.
pub fn stage(
    game: &GameScan,
    registry: &RegistryExport,
    stage_dir: &Path,
) -> Result<Hashes, BackupError> {
    stage_watched(game, registry, stage_dir, &Monitor::default())
}

/// [`stage`], reporting each chunk it copies to `monitor` and stopping once that is cancelled.
/// What it staged by then is completed by the next run.
fn stage_watched(
    game: &GameScan,
    registry: &RegistryExport,
    stage_dir: &Path,
    monitor: &Monitor,
) -> Result<Hashes, BackupError> {
    fs::create_dir_all(stage_dir).map_err(io_error(stage_dir))?;
    let hashes_file = stage_dir.join(HASHES_FILE);
    let previous = staged_hashes(&hashes_file)?;
    let files_dir = stage_dir.join(FILES_DIR);
    let mut staged = Vec::with_capacity(game.files.len());
    for file in &game.files {
        let dest = target_path(&files_dir.join(file.base.dir_name()), &file.tail, false)
            .ok_or_else(|| BackupError::UnsafeTail(file.tail.clone()))?;
        staged.push((file.real.as_path(), dest));
    }
    let keep_all = !game.unreadable.is_empty();
    let mut keep: HashSet<&Path> = staged.iter().map(|(_, dest)| dest.as_path()).collect();
    if !keep_all {
        // Removing first lets a file replace a directory of the same name, or a case change.
        remove_stale(&files_dir, &keep)?;
    }
    let mut vanished = false;
    let mut copied = HashMap::new();
    for (real, dest) in &staged {
        match sync_file(real, dest, monitor)? {
            Synced::Vanished => {
                vanished = true;
                keep.remove(dest.as_path());
            }
            Synced::Kept => {}
            Synced::Copied(sha256) => {
                copied.insert(dest.clone(), sha256);
            }
        }
    }
    if vanished && !keep_all {
        remove_stale(&files_dir, &keep)?;
    }

    let meta_file = stage_dir.join(META_FILE);
    let mut roots = game.roots.clone();
    let mut prefix = game.prefix_origin.clone();
    if keep_all && let Some(staged) = staged_meta(&meta_file)? {
        for root in staged.roots {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        prefix = prefix.or(staged.prefix);
    }
    let meta = SnapshotMeta {
        format: SNAPSHOT_FORMAT,
        title: game.title.clone(),
        roots,
        prefix,
    };
    write_if_changed(&meta_file, &json(&meta))?;
    let registry_file = stage_dir.join(REGISTRY_FILE);
    if !registry.keys.is_empty() {
        write_if_changed(&registry_file, &json(registry))?;
    } else if !keep_all {
        remove_if_exists(&registry_file).map_err(io_error(&registry_file))?;
    }

    let mut files = BTreeMap::new();
    hash_staged(&files_dir, "", &copied, previous.as_ref(), &mut files)?;
    let registry = match sha256_file(&registry_file) {
        Ok(sha256) => Some(sha256),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(io_error(&registry_file)(err)),
    };
    let hashes = Hashes {
        format: HASHES_FORMAT,
        meta: sha256_file(&meta_file).map_err(io_error(&meta_file))?,
        registry,
        files,
        selection: game.selection.clone(),
    };
    write_if_changed(&hashes_file, &json(&hashes))?;
    Ok(hashes)
}

/// The SHA-256 of the `salvajocs.json` [`stage`] writes for `game`; `None` when
/// `game.unreadable` is not empty, since `stage` then keeps the staged meta's roots and prefix.
pub(crate) fn meta_sha256(game: &GameScan) -> Option<String> {
    let meta = SnapshotMeta {
        format: SNAPSHOT_FORMAT,
        title: game.title.clone(),
        roots: game.roots.clone(),
        prefix: game.prefix_origin.clone(),
    };
    game.unreadable
        .is_empty()
        .then(|| sha256_bytes(&json(&meta)))
}

/// The staged `hashes.json`; `None` when there is none or it cannot be parsed, so every file
/// not copied this run is read again.
fn staged_hashes(hashes_file: &Path) -> Result<Option<Hashes>, BackupError> {
    match fs::read(hashes_file) {
        Ok(bytes) => Ok(Hashes::from_json(&bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_error(hashes_file)(err)),
    }
}

/// Adds every regular file below `dir`, whose path below `files/` is `prefix`, to `out`: with
/// its hash from `copied`, else from `previous` when its size and mtime match, else read.
fn hash_staged(
    dir: &Path,
    prefix: &str,
    copied: &HashMap<PathBuf, String>,
    previous: Option<&Hashes>,
    out: &mut BTreeMap<String, FileHash>,
) -> Result<(), BackupError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error(dir)(err)),
    };
    for entry in entries {
        let entry = entry.map_err(io_error(dir))?;
        let path = entry.path();
        let key = format!("{prefix}{}", entry.file_name().to_string_lossy());
        let kind = entry.file_type().map_err(io_error(&path))?;
        if kind.is_dir() {
            hash_staged(&path, &format!("{key}/"), copied, previous, out)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        // Not the listing's metadata, which can lag a file just copied on Windows (ADR-0003).
        let meta = fs::symlink_metadata(&path).map_err(io_error(&path))?;
        let size = meta.len();
        let modified = (meta.modified().ok())
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok());
        let known = (previous.and_then(|previous| previous.files.get(&key)))
            .filter(|entry| entry.size == size && modified.is_some() && entry.modified == modified)
            .map(|entry| entry.sha256.clone());
        let sha256 = match copied.get(&path).cloned().or(known) {
            Some(sha256) => sha256,
            None => sha256_file(&path).map_err(io_error(&path))?,
        };
        out.insert(
            key,
            FileHash {
                sha256,
                size,
                modified,
            },
        );
    }
    Ok(())
}

/// The SHA-256 of the file at `path`, in hex.
pub(crate) fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(hex(hasher)),
            Ok(read) => hasher.update(&buf[..read]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// The SHA-256 of `bytes`, in hex.
pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(hasher)
}

/// The digest of `hasher`, in lowercase hex.
fn hex(hasher: Sha256) -> String {
    (hasher.finalize().iter())
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The staged `salvajocs.json`, `None` when there is none yet.
fn staged_meta(meta_file: &Path) -> Result<Option<SnapshotMeta>, BackupError> {
    let bytes = match fs::read(meta_file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(meta_file)(err)),
    };
    let meta = serde_json::from_slice(&bytes).map_err(|source| BackupError::Meta {
        path: meta_file.to_path_buf(),
        source,
    })?;
    Ok(Some(meta))
}

fn json(value: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("snapshot meta and registry exports always serialize")
}

/// Removes every file below `dir` that is not in `keep`, then the directories left empty.
/// Symlinks are removed, never followed. Returns whether `dir` is empty afterwards.
fn remove_stale(dir: &Path, keep: &HashSet<&Path>) -> Result<bool, BackupError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(io_error(dir)(err)),
    };
    let mut empty = true;
    for entry in entries {
        let entry = entry.map_err(io_error(dir))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(io_error(&path))?;
        if kind.is_dir() {
            if remove_stale(&path, keep)? {
                fs::remove_dir(&path).map_err(io_error(&path))?;
            } else {
                empty = false;
            }
        } else if keep.contains(path.as_path()) {
            empty = false;
        } else {
            fs::remove_file(&path).map_err(io_error(&path))?;
        }
    }
    Ok(empty)
}

/// What [`sync_file`] did.
enum Synced {
    /// The source no longer exists; nothing was copied.
    Vanished,
    /// The staged copy already had the source's size and mtime.
    Kept,
    /// The source was copied; holds the SHA-256 of what was copied, in hex.
    Copied(String),
}

/// Copies `real` to `dest` unless both have the same size and mtime, and gives the copy the
/// source's mtime. Size and mtime are read before copying, so a save written during the copy
/// differs again on the next run and is copied once more.
fn sync_file(real: &Path, dest: &Path, monitor: &Monitor) -> Result<Synced, BackupError> {
    if monitor.is_cancelled() {
        return Err(BackupError::Cancelled);
    }
    let mut source = match File::open(real) {
        Ok(source) => source,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Synced::Vanished),
        Err(err) => return Err(io_error(real)(err)),
    };
    let meta = source.metadata().map_err(io_error(real))?;
    let modified = meta.modified().map_err(io_error(real))?;
    match fs::symlink_metadata(dest) {
        Ok(staged) if staged.len() == meta.len() && staged.modified().ok() == Some(modified) => {
            return Ok(Synced::Kept);
        }
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(io_error(dest)(err)),
        _ => {}
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(io_error(parent))?;
    }
    // Copied beside `dest` and renamed over it: a failed copy leaves no partial file, and a
    // link at `dest` is replaced rather than written through.
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".salvajocs-tmp");
    let tmp = PathBuf::from(tmp);
    remove_if_exists(&tmp).map_err(io_error(&tmp))?;
    let copied = copy_to(&mut source, real, &tmp, dest, modified, monitor);
    if copied.is_err() {
        // Best effort: the copy's own error is the one to report.
        let _ = fs::remove_file(&tmp);
    }
    let sha256 = copied?;
    fs::rename(&tmp, dest).map_err(io_error(dest))?;
    Ok(Synced::Copied(sha256))
}

/// Writes `source` (opened from `real`) into the new file `tmp` and gives it mtime `modified`.
/// Returns the SHA-256 of what it wrote, in hex. A read error names `real`, a write error
/// `dest`. Stops once `monitor` is cancelled.
fn copy_to(
    source: &mut File,
    real: &Path,
    tmp: &Path,
    dest: &Path,
    modified: SystemTime,
    monitor: &Monitor,
) -> Result<String, BackupError> {
    // A fresh writable file rather than `fs::copy`, which would carry a read-only permission
    // over; `create_new` does not follow a link at `tmp`.
    let mut copy = File::options()
        .write(true)
        .create_new(true)
        .open(tmp)
        .map_err(io_error(dest))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let read = match source.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(io_error(real)(err)),
        };
        copy.write_all(&buf[..read]).map_err(io_error(dest))?;
        hasher.update(&buf[..read]);
        if monitor.is_cancelled() {
            return Err(BackupError::Cancelled);
        }
        monitor.moved();
    }
    // The handle closes on return, before the rename: Windows cannot rename an open file.
    copy.set_modified(modified).map_err(io_error(dest))?;
    Ok(hex(hasher))
}

/// Writes `bytes` to `path` unless it already holds exactly them, so an unchanged file keeps
/// its mtime.
fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), BackupError> {
    match fs::read(path) {
        Ok(old) if old == bytes => Ok(()),
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error(path)(err)),
        _ => fs::write(path, bytes).map_err(io_error(path)),
    }
}

/// What [`backup_games`] did for one game, by its [`State`] on this PC (ADR-0035).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stored {
    /// A snapshot was written: the game had no backup yet, was ahead, or was behind, changed on
    /// both sides or of unknown base and in [`ByState::back_up_anyway`]; or it is a safety backup.
    New(SnapshotInfo),
    /// The saves equal the game's newest backup, so none was made.
    UpToDate {
        /// The newest backup, when another host made it.
        elsewhere: Option<SnapshotInfo>,
    },
    /// Another PC made a newer backup and this PC's saves are still its base, and the game is not
    /// in [`ByState::back_up_anyway`], so none was made: it would make older saves the newest.
    Behind {
        /// The newest backup.
        newest: SnapshotInfo,
    },
    /// This PC and another changed the saves since the base, and the game is not in
    /// [`ByState::back_up_anyway`], so none was made.
    ChangedOnBoth {
        /// The newest backup.
        newest: SnapshotInfo,
    },
    /// No base is known, the saves differ from the newest backup, and the game is not in
    /// [`ByState::back_up_anyway`], so none was made.
    UnknownBase {
        /// The newest backup.
        newest: SnapshotInfo,
    },
    /// A safety backup, which rustic found unchanged since this host's last snapshot, so none
    /// was made.
    Unchanged,
}

/// The outcome of one game in [`backup_games`].
#[derive(Debug)]
#[non_exhaustive]
pub struct GameBackup {
    /// The game's title.
    pub title: String,
    /// The game's slug (ADR-0010).
    pub slug: String,
    /// What was stored, or why it failed.
    pub result: Result<Stored, BackupError>,
    /// The base to record for the game ([`sync::record`]): the new snapshot, or the newest
    /// backup the saves equal, with the staged list. `None` when the base stays as it was, the
    /// game failed, or for a safety backup.
    pub base: Option<sync::Base>,
}

impl GameBackup {
    /// The `result` of backing up game `title` with `slug`, with no base to record.
    pub fn new(title: String, slug: String, result: Result<Stored, BackupError>) -> Self {
        Self {
            title,
            slug,
            result,
            base: None,
        }
    }
}

/// What [`backup_games`] decides each game's [`State`] on this PC with (ADR-0035).
pub struct ByState<'a> {
    /// Reads each game's newest backup, and its base snapshot when needed, mapped through the
    /// folder pairs when of the other build (ADR-0021).
    pub mapper: &'a changes::Mapper<'a>,
    /// This PC's bases, as [`sync::load`] reads them.
    pub bases: &'a Bases,
    /// The repository's key in `bases` ([`crate::config::AppConfig::secret_scope`]).
    pub scope: &'a str,
    /// The slugs of the games the user chose to back up even when behind, changed on both sides
    /// or of unknown base.
    pub back_up_anyway: &'a BTreeSet<String>,
}

/// A staged game, as [`backup_games`] read it before writing: its staged list, and what to
/// report instead of storing it with the base to record then; `None` to store it.
type Decided = (Hashes, Option<(Stored, Option<sync::Base>)>);

/// What [`backup_games`] does next, or has done.
#[derive(Debug)]
#[non_exhaustive]
pub enum Step<'a> {
    /// A game is staged and compared with its newest backup.
    Compare(&'a GameScan),
    /// A game's snapshot is written.
    Store(&'a GameScan),
    /// A game is done.
    Done(&'a GameBackup),
}

/// Stages `game` in `stage_root/<slug>` as [`backup_games`] does, with its registry keys read
/// fresh from the scan's `registry_source`, and returns the staged hash list.
///
/// # Errors
/// [`BackupError`] when the registry cannot be read or the game cannot be staged.
pub fn stage_game(game: &GameScan, stage_root: &Path) -> Result<Hashes, BackupError> {
    stage(
        game,
        &read_registry(game)?,
        &stage_root.join(slug(&game.title)),
    )
}

/// Backs up each of `games` as its own snapshot (ADR-0010), one after another: the game is
/// staged in `stage_root/<slug>` with its registry keys read fresh from the scan's
/// `registry_source`, then stored as `/salvajocs/<slug>` with label = title and tags
/// `salvajocs`, `game:<slug>` and `extra_tags` (which must not contain commas).
///
/// With `by_state`, the game's [`State`] on this PC decides ([`sync::state`] on the staged list):
/// it is stored when it has no backup yet or is ahead, and when behind, changed on both sides or
/// of unknown base only if in [`ByState::back_up_anyway`]; otherwise its [`Stored`] says why not.
/// Its newest snapshot that is not a pre-restore one, from any host, is read through the mapper;
/// so is its base snapshot, only when [`sync::Base::to_read`] names it and the repository still
/// has it. A base not recorded is seeded from this host's newest backup of the game. Without
/// `by_state`, as the pre-restore safety backup does, a game is stored unless rustic finds it
/// unchanged since this host's last snapshot.
///
/// The repository is reindexed and its snapshots listed once first; only those failures are
/// returned as `Err`. Every game is staged and read before any is stored. A game's failure is in
/// its [`GameBackup`] and does not stop the others. `progress` gets each [`Step`]: every game is
/// compared first, then each is stored if it needs to be, and done.
///
/// When the repository's [`Monitor`] ([`Storage::watch`]) is cancelled, the outcomes of the games
/// done by then are returned; no snapshot of another game was written.
pub fn backup_games(
    storage: &mut Storage,
    games: &[GameScan],
    stage_root: &Path,
    extra_tags: &[&str],
    by_state: Option<&ByState<'_>>,
    mut progress: impl FnMut(Step<'_>),
) -> Result<Vec<GameBackup>, BackupError> {
    let monitor = storage.monitor();
    let listed = (storage.reindex()).and_then(|()| storage.snapshots("salvajocs"));
    if monitor.is_cancelled() {
        return Ok(Vec::new());
    }
    let snapshots = listed?;
    let host = storage.hostname()?;
    // Read before anything is written: a read after a write would reindex first (ADR-0003).
    let decided: Vec<Result<Decided, BackupError>> = (games.iter())
        .map(|game| {
            if monitor.is_cancelled() {
                return Err(BackupError::Cancelled);
            }
            progress(Step::Compare(game));
            monitor.moved();
            let slug = slug(&game.title);
            let registry = read_registry(game)?;
            let staged = stage_watched(game, &registry, &stage_root.join(&slug), &monitor)?;
            let skip = match by_state {
                Some(by_state) => {
                    decide(storage, by_state, game, &slug, &staged, &snapshots, &host)
                }
                None => None,
            };
            Ok((staged, skip))
        })
        .collect();
    let mut outcomes = Vec::with_capacity(games.len());
    for (game, decided) in games.iter().zip(decided) {
        // Also after comparing: a read that was cancelled made its game look unlike its backup.
        if monitor.is_cancelled() {
            break;
        }
        let slug = slug(&game.title);
        let (result, base) = match decided {
            Err(err) => (Err(err), None),
            Ok((_, Some((stored, base)))) => (Ok(stored), base),
            Ok((staged, None)) => {
                progress(Step::Store(game));
                monitor.next_game();
                let stage_dir = stage_root.join(&slug);
                let result = backup_game(
                    storage,
                    game,
                    &stage_dir,
                    &slug,
                    extra_tags,
                    by_state.is_none(),
                );
                let base = match (&result, by_state) {
                    (Ok(Stored::New(snapshot)), Some(_)) => {
                        Some(sync::Base::new(snapshot.id.clone(), Some(staged)))
                    }
                    _ => None,
                };
                (result, base)
            }
        };
        if result.is_err() && monitor.is_cancelled() {
            break;
        }
        let outcome = GameBackup {
            title: game.title.clone(),
            slug,
            result,
            base,
        };
        progress(Step::Done(&outcome));
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

/// What to report instead of storing the game `slug` (`game`, staged as `staged`), with the base
/// to record then, by its [`State`] on this PC; `None` to store it. Reads its newest of
/// `snapshots` and, when [`sync::Base::to_read`] names one of them, its base snapshot; `host` is
/// this PC's, for the seed.
fn decide(
    storage: &mut Storage,
    by_state: &ByState<'_>,
    game: &GameScan,
    slug: &str,
    staged: &Hashes,
    snapshots: &[SnapshotInfo],
    host: &str,
) -> Option<(Stored, Option<sync::Base>)> {
    let newest = changes::newest(snapshots, slug)?;
    // Failing the game would block its backups for good (ADR-0018): a newest that cannot be read
    // is never equal, as one without a list, and a base that cannot be read is as one forgotten.
    let newest = (by_state.mapper.baseline(storage, newest, game))
        .unwrap_or_else(|_| changes::Baseline::new(newest.clone(), Vec::new(), None, None));
    let base = by_state.bases.base(by_state.scope, slug, snapshots, host);
    let saves = Saves::Staged(staged);
    let to_read = (base.as_deref()).and_then(|base| base.to_read(&saves, &newest));
    let base_backup = (to_read.and_then(|id| snapshots.iter().find(|found| found.id == id)))
        .and_then(|snapshot| by_state.mapper.baseline(storage, snapshot, game).ok());
    let state = sync::state(&saves, Some(&newest), base.as_deref(), base_backup.as_ref());
    let back_up_anyway = by_state.back_up_anyway.contains(slug);
    match state {
        State::NoBackupYet | State::Ahead => None,
        State::Behind | State::ChangedOnBoth | State::UnknownBase if back_up_anyway => None,
        State::UpToDate => {
            let base = sync::Base::new(newest.snapshot.id.clone(), Some(staged.clone()));
            let elsewhere = (newest.snapshot.host != host).then_some(newest.snapshot);
            Some((Stored::UpToDate { elsewhere }, Some(base)))
        }
        State::Behind => {
            let newest = newest.snapshot;
            Some((Stored::Behind { newest }, None))
        }
        State::ChangedOnBoth => {
            let newest = newest.snapshot;
            Some((Stored::ChangedOnBoth { newest }, None))
        }
        State::UnknownBase => {
            let newest = newest.snapshot;
            Some((Stored::UnknownBase { newest }, None))
        }
    }
}

/// Stores the staged `stage_dir` of `game` as its snapshot; with `skip_if_unchanged`, nothing
/// when rustic finds it unchanged since this host's last snapshot.
fn backup_game(
    storage: &mut Storage,
    game: &GameScan,
    stage_dir: &Path,
    slug: &str,
    extra_tags: &[&str],
    skip_if_unchanged: bool,
) -> Result<Stored, BackupError> {
    let game_tag = format!("game:{slug}");
    let mut tags = vec!["salvajocs", game_tag.as_str()];
    tags.extend_from_slice(extra_tags);
    let as_path = format!("/salvajocs/{slug}");
    let written = (storage.backup_dir(stage_dir, &as_path, &tags, &game.title, skip_if_unchanged))?;
    Ok(written.map_or(Stored::Unchanged, Stored::New))
}

/// Exports `game.registry_keys` from the source the scan recorded. A source that cannot be read
/// now is an error, never an empty export, which would drop `registry.json` from the snapshot.
fn read_registry(game: &GameScan) -> Result<RegistryExport, BackupError> {
    match &game.registry_source {
        None => Ok(RegistryExport::default()),
        Some(RegistrySource::WinePrefix(prefix)) => {
            let path = prefix.join("user.reg");
            let text = fs::read_to_string(&path).map_err(io_error(&path))?;
            RegFile::parse(&text)
                .and_then(|file| file.export(&game.registry_keys))
                .map_err(|source| BackupError::WineRegistry { path, source })
        }
        #[cfg(windows)]
        Some(RegistrySource::Windows) => Ok(crate::registry::windows::export(&game.registry_keys)?),
        #[cfg(not(windows))]
        Some(RegistrySource::Windows) => Err(BackupError::NoWindowsRegistry),
    }
}

/// The registry keys of a scanned game as they are now, each exported on its own, so that the
/// keys a backup leaves out can still be chosen. Lets a preview tell what Back up would stage
/// besides the files (ADR-0035).
#[derive(Debug, Clone, Default)]
pub struct ScannedRegistry(Option<BTreeMap<String, RegistryExport>>);

impl ScannedRegistry {
    /// Reads the keys of `game` from its registry source. Keys that cannot be read are no error
    /// here: what they hold is then unknown.
    pub fn read(game: &GameScan) -> Self {
        let export = |key: &String| {
            let mut alone = game.clone();
            alone.registry_keys = vec![key.clone()];
            Some((key.clone(), read_registry(&alone).ok()?))
        };
        Self(game.registry_keys.iter().map(export).collect())
    }

    /// Whether a backup of `game`, filtered as the backup stores it, would stage the
    /// `salvajocs.json` and `registry.json` that `list` hashes; `None` when that is unknown, as
    /// some path or key of the game could not be read.
    pub(crate) fn same_extras(&self, game: &GameScan, list: &Hashes) -> Option<bool> {
        let meta = meta_sha256(game).map(|meta| meta == list.meta);
        let registry = self.sha256(game).map(|registry| registry == list.registry);
        match (meta, registry) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    }

    /// The SHA-256 of the `registry.json` [`stage`] writes for `game`, the inner `None` when it
    /// writes none; `None` when the keys are unknown.
    fn sha256(&self, game: &GameScan) -> Option<Option<String>> {
        let mut all = RegistryExport::default();
        if game.registry_source.is_some() {
            let read = self.0.as_ref()?;
            for key in &game.registry_keys {
                all.keys.extend(read.get(key)?.keys.clone());
            }
        }
        Some((!all.keys.is_empty()).then(|| sha256_bytes(&json(&all))))
    }
}

#[cfg(test)]
mod tests;
