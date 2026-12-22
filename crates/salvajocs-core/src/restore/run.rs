//! The runtime side of a restore: the restore list, the default targets, fetching a snapshot
//! and running a plan behind a safety backup (ADR-0005, ADR-0006, ADR-0010).

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::slice;
use std::time::SystemTime;

use serde::Deserialize;
use serde::de::{DeserializeOwned, IntoDeserializer, value};

use super::delete::lowered;
use super::{Delete, RestorePlan, StagedGame, Write};
use crate::backup::{BackupError, Stored, backup_games};
use crate::changes::{BackedUp, FileState};
use crate::config::AppConfig;
use crate::crossbuild::{self, Family, SnapshotRoot, pair_side};
use crate::layout::{self, Base, Context, FILES_DIR, GameVars, Hashes, META_FILE, REGISTRY_FILE};
use crate::manifest::{CustomGame, GameEntry, Manifest, Pair, merge_custom};
#[cfg(windows)]
use crate::registry::windows::WindowsRegistryError;
use crate::registry::wine::RegFile;
use crate::registry::{RegistryError, RegistryExport, is_under, lowered_below};
use crate::scan::{Environment, FoundFile, GameScan, RegistrySource};
use crate::storage::{EntryKind, SnapshotFile, SnapshotInfo, Storage, StorageError};

mod defaults;

pub use defaults::{DefaultTargets, PrefixReason, default_targets, describe_prefix};

/// The extra tag of a safety backup made before a restore (ADR-0010).
pub const PRE_RESTORE_TAG: &str = "pre-restore";

/// The most bytes [`read`] takes of a `salvajocs.json`, `registry.json` or `hashes.json`, each
/// read whole into memory from a snapshot that is untrusted.
pub(crate) const MAX_JSON_BYTES: u64 = 64 << 20;

/// The snapshots of one game in the restore list.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GameBackups {
    /// The game's slug, from its `game:<slug>` tag.
    pub slug: String,
    /// The game's title, the label of its newest snapshot.
    pub title: String,
    /// Every snapshot of the game from every host, newest first.
    pub snapshots: Vec<SnapshotInfo>,
    /// The index in `snapshots` of the newest one without [`PRE_RESTORE_TAG`]; `None` when
    /// there is none.
    pub default: Option<usize>,
}

impl GameBackups {
    /// A game's backups from their fields.
    pub fn new(
        slug: String,
        title: String,
        snapshots: Vec<SnapshotInfo>,
        default: Option<usize>,
    ) -> Self {
        Self {
            slug,
            title,
            snapshots,
            default,
        }
    }
}

/// Lists every game in the repository with its snapshots from all hosts, sorted by title
/// (ADR-0010). A `pre-restore` snapshot is listed but never the default.
///
/// # Errors
/// The repository error when the snapshots cannot be read.
pub fn list(storage: &Storage) -> Result<Vec<GameBackups>, StorageError> {
    let mut games: BTreeMap<String, Vec<SnapshotInfo>> = BTreeMap::new();
    for snapshot in storage.snapshots("salvajocs")? {
        let Some(slug) = snapshot
            .tags
            .iter()
            .find_map(|tag| tag.strip_prefix("game:"))
        else {
            continue;
        };
        games.entry(slug.to_owned()).or_default().push(snapshot);
    }
    let mut list: Vec<GameBackups> = games
        .into_iter()
        .map(|(slug, snapshots)| GameBackups {
            slug,
            title: snapshots[0].label.clone(),
            default: snapshots
                .iter()
                .position(|snapshot| !snapshot.tags.iter().any(|tag| tag == PRE_RESTORE_TAG)),
            snapshots,
        })
        .collect();
    list.sort_by(|a, b| a.title.cmp(&b.title));
    Ok(list)
}

/// What the manifest and the custom games say about one game, as a restore needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GameInfo {
    /// The manifest entry with the custom game applied (`manifest::merge_custom`); `None` when
    /// neither has the title.
    pub entry: Option<GameEntry>,
    /// The custom game's saved pairs (ADR-0011).
    pub pairs: Vec<Pair>,
    /// The pairs of the custom game's file rows (`CustomGame::file_pairs`) that no saved skip
    /// names. They only propose mappings and declare no roots (ADR-0016).
    pub row_pairs: Vec<Pair>,
    /// The custom game's saved skips (ADR-0011).
    pub skips: Vec<String>,
}

/// The entry, pairs, row pairs and skips of `title` from `manifest` and the `custom` games, the
/// input [`super::prepare`] takes besides the snapshot, targets, variables and choices.
pub fn game_info(title: &str, manifest: &Manifest, custom: &[CustomGame]) -> GameInfo {
    let mut merged = Manifest {
        games: (manifest.games.get(title))
            .map(|entry| (title.to_owned(), entry.clone()))
            .into_iter()
            .collect(),
    };
    merge_custom(&mut merged, custom);
    let custom = || custom.iter().filter(|game| game.name == title);
    let skips: Vec<String> = custom().flat_map(|game| game.skips.clone()).collect();
    // A skip the user saved wins over a row's mapping of the same root.
    let skipped = |pair: &Pair| {
        [Family::Linux, Family::Windows].into_iter().any(|family| {
            let Some((base, rest)) = crossbuild::classify(pair_side(pair, family), family) else {
                return false;
            };
            skips.iter().any(|skip| {
                crossbuild::classify(skip, family).is_some_and(|(skip_base, skip_rest)| {
                    skip_base == base
                        && match family {
                            Family::Windows => skip_rest.eq_ignore_ascii_case(&rest),
                            Family::Linux => skip_rest == rest,
                        }
                })
            })
        })
    };
    GameInfo {
        entry: merged.games.remove(title),
        pairs: custom().flat_map(|game| game.pairs.clone()).collect(),
        row_pairs: custom()
            .flat_map(CustomGame::file_pairs)
            .filter(|pair| !skipped(pair))
            .collect(),
        skips,
    }
}

/// The template variables of `title` for a restore, built as the scan builds them: the install
/// dirs and Steam id of `entry` (the manifest entry with its custom game applied, see
/// `manifest::merge_custom`) and the roots of `env` and `config`.
pub fn game_vars(
    title: &str,
    entry: Option<&GameEntry>,
    config: &AppConfig,
    env: &Environment,
) -> GameVars {
    let install_dirs = entry
        .map(|entry| entry.install_dir.keys().cloned().collect())
        .unwrap_or_default();
    let steam_id = entry.and_then(|entry| entry.steam.as_ref()?.id);
    GameVars::new(
        title,
        install_dirs,
        &crate::scan::roots(config, env),
        steam_id.map(|id| id.to_string()),
    )
}

/// Why [`fetch`], [`read`] or [`download`] failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FetchError {
    /// The snapshot has no `game:<slug>` tag with a plain slug.
    #[error("snapshot {0} is not a game backup")]
    NotAGame(String),
    /// The snapshot's game has no `salvajocs.json`.
    #[error("snapshot {0} has no salvajocs.json")]
    NoMeta(String),
    /// The downloaded game differs from the one planned.
    #[error("snapshot {0} does not hold the planned files")]
    NotAsPlanned(String),
    /// The work dir holds files, which would be taken for staged files.
    #[error("the work dir is not empty: {0}")]
    WorkDirNotEmpty(PathBuf),
    /// An entry of `files/` is not a base directory.
    #[error("not a base directory in the snapshot: {0}")]
    UnknownBase(String),
    /// `files/` is not a real directory, or `salvajocs.json` or `registry.json` not a regular
    /// file (a symlink, for instance).
    #[error("unexpected file type in the snapshot: {0}")]
    WrongKind(PathBuf),
    /// The restored game could not be read.
    #[error("I/O failed on {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// `salvajocs.json` or `registry.json` cannot be parsed.
    #[error("cannot parse {path}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    /// The repository failed.
    #[error("repository error")]
    Storage(#[from] StorageError),
}

fn fetch_io(path: &Path) -> impl FnOnce(io::Error) -> FetchError + '_ {
    move |source| FetchError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Restores the staged game `/salvajocs/<slug>` of `snapshot` into `work_dir`, which must be
/// absent or empty, and reads it back (ADR-0004). The result is untrusted until
/// [`super::plan`] validates it. Files are sorted by base and tail.
///
/// # Errors
/// [`FetchError::NotAGame`] without a `game:` tag, [`FetchError::WorkDirNotEmpty`],
/// [`FetchError::UnknownBase`] for an entry of `files/` that is no base directory,
/// [`FetchError::WrongKind`] for a symlinked `files/` or JSON file, and the repository, I/O or
/// JSON error otherwise.
pub fn fetch(
    storage: &mut Storage,
    snapshot: &SnapshotInfo,
    work_dir: &Path,
) -> Result<StagedGame, FetchError> {
    let slug = game_slug(snapshot)?;
    match fs::read_dir(work_dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(FetchError::WorkDirNotEmpty(work_dir.to_path_buf()));
            }
        }
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(fetch_io(work_dir)(err)),
        Err(_) => {}
    }
    storage.restore_path(&snapshot.id, &format!("/salvajocs/{slug}"), work_dir)?;

    let meta_file = work_dir.join(META_FILE);
    exists_as(&meta_file, false)?;
    let meta = read_json(&meta_file)?;
    let registry_file = work_dir.join(REGISTRY_FILE);
    let registry = if exists_as(&registry_file, false)? {
        Some(read_json(&registry_file)?)
    } else {
        None
    };
    let mut files = Vec::new();
    let files_dir = work_dir.join(FILES_DIR);
    if exists_as(&files_dir, true)? {
        for entry in fs::read_dir(&files_dir).map_err(fetch_io(&files_dir))? {
            let entry = entry.map_err(fetch_io(&files_dir))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = (entry.file_type())
                .map_err(fetch_io(&entry.path()))?
                .is_dir();
            let base = parse_base(&name)
                .filter(|_| is_dir)
                .ok_or(FetchError::UnknownBase(name))?;
            let mut tails = Vec::new();
            collect_tails(&entry.path(), "", &mut tails)?;
            files.extend(tails.into_iter().map(|tail| (base, tail)));
        }
    }
    files.sort();
    Ok(StagedGame {
        root: work_dir.to_path_buf(),
        meta,
        files,
        registry,
    })
}

/// The plain slug of the game `snapshot` holds, from its `game:<slug>` tag.
fn game_slug(snapshot: &SnapshotInfo) -> Result<&str, FetchError> {
    (snapshot.tags.iter())
        .find_map(|tag| tag.strip_prefix("game:"))
        .filter(|slug| layout::is_plain_component(slug))
        .ok_or_else(|| FetchError::NotAGame(snapshot.id.clone()))
}

/// The base a directory of `files/` named `name` holds.
pub(crate) fn parse_base(name: &str) -> Option<Base> {
    let deserializer = IntoDeserializer::<value::Error>::into_deserializer(name);
    Base::deserialize(deserializer).ok()
}

/// A game's snapshot as [`read`] lists it, before anything is downloaded.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Listed {
    /// The snapshot listed, the one [`download`] downloads.
    pub snapshot: SnapshotInfo,
    /// The staged game; its `root` is the work dir [`download`] fills.
    pub staged: StagedGame,
    /// Every entry of the game's staged directory, below it, sorted by path.
    pub listing: Vec<SnapshotFile>,
    /// Its hash list, when it has one that [`crate::changes::verified`] accepts.
    pub hashes: Option<Hashes>,
}

/// Reads the staged game `/salvajocs/<slug>` of `snapshot` from its listing and its
/// `salvajocs.json`, `registry.json` and `hashes.json` alone, without downloading its files
/// (ADR-0020). Gives what [`fetch`] into `work_dir` would, with `work_dir` as the root, and
/// refuses what it refuses. Writes nothing.
///
/// # Errors
/// [`FetchError::NotAGame`] without a `game:` tag, [`FetchError::NoMeta`] without a
/// `salvajocs.json`, [`FetchError::UnknownBase`] for an entry of `files/` that is no base
/// directory, [`FetchError::WrongKind`] for a `files/` that is no directory or a JSON file that
/// is no regular file, and the repository or JSON error otherwise.
pub fn read(
    storage: &mut Storage,
    snapshot: &SnapshotInfo,
    work_dir: &Path,
) -> Result<Listed, FetchError> {
    read_capped(storage, snapshot, work_dir, MAX_JSON_BYTES)
}

/// [`read`] taking at most `cap` bytes of each JSON file, by its listed size and, since a
/// crafted snapshot lies about it, as the bytes are read.
fn read_capped(
    storage: &mut Storage,
    snapshot: &SnapshotInfo,
    work_dir: &Path,
    cap: u64,
) -> Result<Listed, FetchError> {
    let slug = game_slug(snapshot)?;
    let dir = format!("/salvajocs/{slug}");
    let mut listing = storage.snapshot_entries(&snapshot.id, &dir)?;
    // Sorted, so `Listed::source` finds a write's entry in a game of thousands of files.
    listing.sort_by(|a, b| a.path.cmp(&b.path));
    let mut read_listed = |name: &str| {
        let local = work_dir.join(name);
        let too_large = || fetch_io(&local)(io::ErrorKind::FileTooLarge.into());
        if (listing.iter()).any(|entry| entry.path == name && entry.size > cap) {
            return Err(too_large());
        }
        let bytes = match storage.read_file_if_present(&snapshot.id, &format!("{dir}/{name}"), cap)
        {
            Err(StorageError::TooLarge { .. }) => return Err(too_large()),
            read => read?,
        }
        .ok_or_else(|| fetch_io(&local)(io::ErrorKind::NotFound.into()))?;
        Ok::<_, FetchError>((bytes, local))
    };
    if !listed_as(&listing, META_FILE, false, work_dir)? {
        return Err(FetchError::NoMeta(snapshot.id.clone()));
    }
    let (bytes, path) = read_listed(META_FILE)?;
    let meta = parse_json(&bytes, &path)?;
    let registry = if listed_as(&listing, REGISTRY_FILE, false, work_dir)? {
        let (bytes, path) = read_listed(REGISTRY_FILE)?;
        Some(parse_json(&bytes, &path)?)
    } else {
        None
    };
    let mut files = Vec::new();
    if listed_as(&listing, FILES_DIR, true, work_dir)? {
        let prefix = format!("{FILES_DIR}/");
        for entry in &listing {
            let Some(below) = entry.path.strip_prefix(&prefix) else {
                continue;
            };
            let (name, tail) = below.split_once('/').unzip();
            let name = name.unwrap_or(below);
            let is_dir = entry.kind == EntryKind::Dir;
            let base = parse_base(name)
                .filter(|_| tail.is_some() || is_dir)
                .ok_or_else(|| FetchError::UnknownBase(name.to_owned()))?;
            // As `fetch` lists them: every entry below a base dir but a directory.
            if let Some(tail) = tail.filter(|_| !is_dir) {
                files.push((base, tail.to_owned()));
            }
        }
    }
    files.sort();
    let hashes = crate::changes::hash_list(storage, &snapshot.id, &dir, &listing)?;
    Ok(Listed {
        snapshot: snapshot.clone(),
        staged: StagedGame {
            root: work_dir.to_path_buf(),
            meta,
            files,
            registry,
        },
        listing,
        hashes,
    })
}

impl Listed {
    /// A listed game from its fields; `listing` is sorted by path. `snapshot` must be the one
    /// `staged` and `listing` were read from, as [`download`] downloads it.
    pub fn new(
        snapshot: SnapshotInfo,
        staged: StagedGame,
        mut listing: Vec<SnapshotFile>,
        hashes: Option<Hashes>,
    ) -> Self {
        listing.sort_by(|a, b| a.path.cmp(&b.path));
        Self {
            snapshot,
            staged,
            listing,
            hashes,
        }
    }

    /// The entry of the listing that `write` copies, by `write.source` below `staged.root`;
    /// `None` when the listing has none.
    pub fn source(&self, write: &Write) -> Option<&SnapshotFile> {
        let below = write.source.strip_prefix(&self.staged.root).ok()?;
        let parts: Vec<_> = (below.components())
            .map(|part| part.as_os_str().to_string_lossy())
            .collect();
        let path = parts.join("/");
        let at = (self.listing)
            .binary_search_by(|entry| entry.path.as_str().cmp(&path))
            .ok()?;
        Some(&self.listing[at])
    }

    /// The plain slug of the game the snapshot holds, from its `game:<slug>` tag; `None` when it
    /// has none.
    pub fn slug(&self) -> Option<&str> {
        game_slug(&self.snapshot).ok()
    }

    /// The snapshot's copy of the file `write` copies, for [`crate::changes::details`]: its path
    /// below `files/`, size, mtime and the hash its list gives. `None` when the listing has no
    /// regular file there.
    pub fn backed_up(&self, write: &Write) -> Option<BackedUp> {
        let entry = self
            .source(write)
            .filter(|entry| entry.kind == EntryKind::File)?;
        let path = entry.path.strip_prefix(&format!("{FILES_DIR}/"))?;
        let sha256 = (self.hashes.as_ref())
            .and_then(|hashes| hashes.files.get(path))
            .map(|file| file.sha256.clone());
        Some(BackedUp {
            snapshot: self.snapshot.clone(),
            path: path.to_owned(),
            size: entry.size,
            modified: entry.modified,
            sha256,
        })
    }
}

/// Whether `listing` has `name`, as a directory with `dir` or a regular file without; the
/// listing's [`exists_as`], with the error naming `name` in `work_dir`.
fn listed_as(
    listing: &[SnapshotFile],
    name: &str,
    dir: bool,
    work_dir: &Path,
) -> Result<bool, FetchError> {
    let wanted = if dir { EntryKind::Dir } else { EntryKind::File };
    match listing.iter().find(|entry| entry.path == name) {
        None => Ok(false),
        Some(entry) if entry.kind == wanted => Ok(true),
        Some(_) => Err(FetchError::WrongKind(work_dir.join(name))),
    }
}

/// Downloads the game of `listed.snapshot` into `listed.staged.root`, which must be absent or
/// empty, by [`fetch`], so its checks run again on the real files. Taking the snapshot from
/// `listed` writes the planned snapshot's bytes, even where another one has the same paths.
///
/// # Errors
/// [`FetchError::NotAsPlanned`] when the downloaded game differs from `listed.staged`, and any
/// error of [`fetch`].
pub fn download(storage: &mut Storage, listed: &Listed) -> Result<(), FetchError> {
    let (snapshot, planned) = (&listed.snapshot, &listed.staged);
    if fetch(storage, snapshot, &planned.root)? != *planned {
        return Err(FetchError::NotAsPlanned(snapshot.id.clone()));
    }
    Ok(())
}

/// Whether `path` exists, as a real directory with `dir` or a regular file without. A snapshot
/// is untrusted, so a symlink here would read host data as staged.
fn exists_as(path: &Path, dir: bool) -> Result<bool, FetchError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if (if dir { meta.is_dir() } else { meta.is_file() }) => Ok(true),
        Ok(_) => Err(FetchError::WrongKind(path.to_path_buf())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(fetch_io(path)(err)),
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, FetchError> {
    let bytes = fs::read(path).map_err(fetch_io(path))?;
    parse_json(&bytes, path)
}

/// `bytes`, read from `path`, parsed as JSON.
fn parse_json<T: DeserializeOwned>(bytes: &[u8], path: &Path) -> Result<T, FetchError> {
    serde_json::from_slice(bytes).map_err(|source| FetchError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// Pushes the `/`-separated tail of every non-directory below `dir`, after `prefix`. A symlink
/// is listed, never followed, so the restore can refuse it.
fn collect_tails(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), FetchError> {
    for entry in fs::read_dir(dir).map_err(fetch_io(dir))? {
        let entry = entry.map_err(fetch_io(dir))?;
        let path = entry.path();
        let name = entry.file_name();
        let tail = match prefix {
            "" => name.to_string_lossy().into_owned(),
            _ => format!("{prefix}/{}", name.to_string_lossy()),
        };
        if entry.file_type().map_err(fetch_io(&path))?.is_dir() {
            collect_tails(&path, &tail, out)?;
        } else {
            out.push(tail);
        }
    }
    Ok(())
}

/// Why [`run`] wrote no file or registry key.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// The plan replaces registry keys in a Wine prefix while a wineserver runs, which would
    /// overwrite them on its next save (ADR-0006).
    #[error("a wineserver is running: close every Wine and Proton program first")]
    WineserverRunning,
    /// An overridden target exists but has no `Absolute`/`WinAbsolute` tail (such as a UNC
    /// path), so the safety backup cannot hold it.
    #[error("cannot back up the overridden target {0}")]
    UnstageableTarget(PathBuf),
    /// A target changed, appeared or went while the safety backup was made, so the backup may
    /// not hold what a write would replace.
    #[error(
        "{0} changed while the safety backup was made: close the game first, then restore again"
    )]
    ChangedDuringSafetyBackup(PathBuf),
    /// The safety backup failed.
    #[error("the safety backup failed, nothing was restored")]
    SafetyBackup(#[from] BackupError),
}

/// Why one write, or the registry, of a plan was not applied.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ApplyError {
    /// The staged source is a symlink or anything else but a regular file.
    #[error("the staged file is not a regular file")]
    SourceNotAFile,
    /// The target's final component is a symlink, which is never written through.
    #[error("target is a symlink")]
    TargetIsSymlink,
    /// The file to delete is a directory or anything else but a regular file.
    #[error("the file to delete is not a regular file")]
    TargetNotAFile,
    /// A write of the same restore targets the file to delete, which it keeps.
    #[error("the restore writes this file")]
    WrittenByTheRestore,
    /// The file to delete changed after the safety backup copied it, so it is kept.
    #[error("the file changed after the safety backup")]
    ChangedSinceSafetyBackup,
    /// Reading or writing failed.
    #[error("I/O failed on {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The prefix's `user.reg` cannot be parsed or the keys cannot be replaced.
    #[error("cannot update the registry in {path}")]
    WineRegistry {
        path: PathBuf,
        #[source]
        source: RegistryError,
    },
    /// The live Windows registry cannot be written.
    #[cfg(windows)]
    #[error("cannot write the Windows registry")]
    WindowsRegistry(#[from] WindowsRegistryError),
    /// The plan's registry target has no registry this OS can write.
    #[error("the registry target cannot be written on this OS")]
    NoRegistry,
}

fn apply_io(path: &Path) -> impl FnOnce(io::Error) -> ApplyError + '_ {
    move |source| ApplyError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The safety backup [`run`] made before writing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SafetyBackup {
    /// No target file and none of the replaced registry keys existed, so none was needed.
    NothingExisted,
    /// The repository already held exactly that state, so no snapshot was added.
    Unchanged,
    /// The new [`PRE_RESTORE_TAG`] snapshot.
    Created(SnapshotInfo),
}

/// What [`run`] did.
#[derive(Debug)]
#[non_exhaustive]
pub struct RestoreReport {
    /// The safety backup.
    pub safety_backup: SafetyBackup,
    /// The outcome of each of the plan's writes, in order.
    pub files: Vec<Result<(), ApplyError>>,
    /// The outcome of the registry restore; `None` when the plan has none.
    pub registry: Option<Result<(), ApplyError>>,
    /// The outcome of each of the plan's deletions, in order; a file already gone is `Ok`.
    pub deletes: Vec<Result<(), ApplyError>>,
}

impl RestoreReport {
    /// A report from its fields.
    pub fn new(
        safety_backup: SafetyBackup,
        files: Vec<Result<(), ApplyError>>,
        registry: Option<Result<(), ApplyError>>,
        deletes: Vec<Result<(), ApplyError>>,
    ) -> Self {
        Self {
            safety_backup,
            files,
            registry,
            deletes,
        }
    }
}

/// Runs `plan` for the game `title`; the only way a restore writes (ADR-0005):
/// 1. a registry restore into a Wine prefix is refused while `wineserver_running` says so
///    (ADR-0006); it is asked again after the safety backup, which can take long, and before
///    the first write;
/// 2. whatever the plan overwrites is backed up as a snapshot of `title` tagged
///    [`PRE_RESTORE_TAG`], with `roots` for the target roots it covers: existing target files
///    (an overridden one by its full path under `Absolute`/`WinAbsolute`) and the registry
///    subtrees it replaces. It is staged in `stage_root`, which must not be the backup mirror's
///    since staging removes files. Nothing existing at the targets counts as success. When a
///    target of a write is not as it was before this backup, nothing is written: a running game
///    may have saved, and that save would be lost;
/// 3. each write is copied into a temp file renamed over its target, then the registry keys
///    are replaced. A staged source that is not a regular file and a target that is a symlink
///    are refused; symlinked parent directories are followed (Proton's legacy dirs);
/// 4. each of `plan.deletes` that the safety backup holds is removed (ADR-0036). A symlink, a
///    directory or anything else but a regular file is refused, so no folder is ever removed,
///    and so are a file a write of the plan targets (ASCII case ignored) and a file whose size
///    or mtime changed since the safety backup.
///
/// Per-file, registry and deletion failures in steps 3 and 4 are in the [`RestoreReport`]; the
/// rest goes on.
///
/// # Errors
/// [`RunError::WineserverRunning`], [`RunError::UnstageableTarget`],
/// [`RunError::ChangedDuringSafetyBackup`] or [`RunError::SafetyBackup`]; then nothing was
/// written but, after the second checks, the safety backup.
pub fn run(
    storage: &mut Storage,
    title: &str,
    plan: &RestorePlan,
    stage_root: &Path,
    wineserver_running: impl Fn() -> bool,
) -> Result<RestoreReport, RunError> {
    let blocked =
        || matches!(plan.registry, Some((_, Context::WinePrefix { .. }))) && wineserver_running();
    if blocked() {
        return Err(RunError::WineserverRunning);
    }
    let checks: Vec<_> = plan.writes.iter().map(check).collect();
    // An override can move a write onto a file to delete; the restore keeps what it writes.
    let written: HashSet<PathBuf> = (plan.writes.iter())
        .map(|write| lowered(&write.target))
        .collect();
    let delete_checks: Vec<_> = (plan.deletes.iter())
        .map(|delete| match written.contains(&lowered(&delete.target)) {
            true => Err(ApplyError::WrittenByTheRestore),
            false => check_delete(delete),
        })
        .collect();
    let mut existing = GameScan {
        title: title.to_owned(),
        files: Vec::new(),
        roots: Vec::new(),
        registry_keys: Vec::new(),
        registry_source: None,
        prefixes: Vec::new(),
        prefix_origin: None,
        unreadable: Vec::new(),
        // A safety backup is not filtered by the selection, so it records no rules.
        selection: BTreeMap::new(),
    };
    for (write, check) in plan.writes.iter().zip(&checks) {
        let Ok(Some((size, _))) = *check else {
            continue;
        };
        let (file, root) = staged_target(write)
            .ok_or_else(|| RunError::UnstageableTarget(write.target.clone()))?;
        existing.files.push(FoundFile {
            base: file.0,
            tail: file.1,
            real: write.target.clone(),
            size,
            modified: None,
        });
        if !existing.roots.contains(&root) {
            existing.roots.push(root);
        }
    }
    for (delete, check) in plan.deletes.iter().zip(&delete_checks) {
        let Ok(Some((size, _))) = *check else {
            continue;
        };
        existing.files.push(FoundFile {
            base: delete.target_file.0,
            tail: delete.target_file.1.clone(),
            real: delete.target.clone(),
            size,
            modified: None,
        });
        if !existing.roots.contains(&delete.target_root) {
            existing.roots.push(delete.target_root.clone());
        }
    }
    if let Some((export, ctx)) = &plan.registry {
        // Whole subtrees, kept keys below included, so an undo needs no record of them.
        existing.registry_keys = safety_keys(export, &plan.registry_kept, ctx);
        existing.registry_source = registry_source(&existing.registry_keys, ctx);
    }
    let safety_backup = if existing.files.is_empty() && existing.registry_source.is_none() {
        SafetyBackup::NothingExisted
    } else {
        let tags = [PRE_RESTORE_TAG];
        let games = slice::from_ref(&existing);
        let mut outcomes = backup_games(storage, games, stage_root, &tags, None, |_| {})?;
        let outcome = outcomes.pop().expect("one outcome per game");
        match outcome.result? {
            Stored::New(snapshot) => SafetyBackup::Created(snapshot),
            Stored::Unchanged => SafetyBackup::Unchanged,
            // Only a backup by state reports these; the safety backup is not one.
            Stored::UpToDate { .. }
            | Stored::Behind { .. }
            | Stored::ChangedOnBoth { .. }
            | Stored::UnknownBase { .. } => SafetyBackup::Unchanged,
        }
    };

    // The safety backup can take long enough for a game to start since the first check.
    if blocked() {
        return Err(RunError::WineserverRunning);
    }
    // All of them before the first write, so a refused restore leaves no mix of saves.
    for (write, before) in plan.writes.iter().zip(&checks) {
        if let Ok(before) = before
            && !check_target(write).is_ok_and(|now| now == *before)
        {
            return Err(RunError::ChangedDuringSafetyBackup(write.target.clone()));
        }
    }
    let files = (plan.writes.iter().zip(checks))
        .map(|(write, check)| check.and_then(|_| apply_file(write)))
        .collect();
    let registry = (plan.registry.as_ref())
        .map(|(export, ctx)| apply_registry(export, &plan.registry_kept, ctx));
    let deletes = (plan.deletes.iter().zip(delete_checks))
        .map(|(delete, check)| check.and_then(|seen| apply_delete(delete, seen)))
        .collect();
    Ok(RestoreReport {
        safety_backup,
        files,
        registry,
        deletes,
    })
}

/// The `(base, tail)` key and root the safety backup stages `write`'s target under; after an
/// override, the absolute key, or `None` when the target has none
/// ([`RunError::UnstageableTarget`]).
pub fn staged_target(write: &Write) -> Option<((Base, String), SnapshotRoot)> {
    match (&write.target_file, &write.target_root) {
        (Some(file), Some(root)) => Some((file.clone(), root.clone())),
        _ => {
            let tail = layout::tail_of(&write.target, Path::new(""))?;
            let base = if cfg!(windows) {
                Base::WinAbsolute
            } else {
                Base::Absolute
            };
            Some(((base, tail.clone()), (base, tail)))
        }
    }
}

/// Where the safety backup reads the `keys` a restore into `ctx` replaces; `None` when none of
/// them exists there, so nothing is lost. A source that cannot be read is kept, so the backup
/// fails on it rather than the restore overwriting what it could not save.
fn registry_source(keys: &[String], ctx: &Context) -> Option<RegistrySource> {
    match ctx {
        Context::WinePrefix { prefix, .. } => {
            let holds_keys = match fs::read_to_string(prefix.join("user.reg")) {
                // No `user.reg`, no keys to lose; applying reports it missing.
                Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                Err(_) => true,
                Ok(text) => holds_keys(RegFile::parse(&text).and_then(|file| file.export(keys))),
            };
            holds_keys.then(|| RegistrySource::WinePrefix(prefix.clone()))
        }
        #[cfg(windows)]
        Context::WindowsNative(_) => {
            holds_keys(crate::registry::windows::export(keys)).then_some(RegistrySource::Windows)
        }
        // Off Windows the backup reports that the live registry cannot be read.
        #[cfg(not(windows))]
        Context::WindowsNative(_) => Some(RegistrySource::Windows),
        Context::Linux(_) => None,
    }
}

/// The keys the safety backup exports for a registry restore into `ctx` that writes `write` and
/// keeps `kept`: every written key and, for a written key `ctx` lacks, its nearest ancestor that
/// `ctx` has within the plan's keys, unless a written key covers it (ADR-0026). An undo then
/// replaces that ancestor whole and so removes the key the restore created.
fn safety_keys(write: &RegistryExport, kept: &[String], ctx: &Context) -> Vec<String> {
    let mut keys: Vec<String> = write.keys.keys().cloned().collect();
    // Without kept keys, every ancestor in the plan is written and covers the new key.
    if kept.is_empty() {
        return keys;
    }
    let plan: Vec<&String> = write.keys.keys().chain(kept).collect();
    let roots: Vec<&str> = (plan.iter())
        .filter(|key| {
            !plan
                .iter()
                .any(|above| above.len() < key.len() && is_under(key, above))
        })
        .map(|key| key.as_str())
        .collect();
    // A source that cannot be read adds nothing: the safety backup fails on it anyway.
    let Some(here) = read_keys(&roots, ctx) else {
        return keys;
    };
    let here: Vec<String> = here.keys.keys().map(|key| key.to_lowercase()).collect();
    let exists = |key: &str| {
        let key = key.to_lowercase();
        (here.iter()).any(|found| *found == key || lowered_below(found, &key))
    };
    for key in write.keys.keys().filter(|key| !exists(key)) {
        let Some(root) = roots.iter().find(|root| is_under(key, root)) else {
            continue;
        };
        let ancestor = (key.rmatch_indices('\\').map(|(at, _)| &key[..at]))
            .take_while(|above| is_under(above, root))
            .find(|above| exists(above));
        if let Some(ancestor) = ancestor
            && !write.keys.keys().any(|written| is_under(ancestor, written))
        {
            keys.push(ancestor.to_owned());
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

/// `keys` with everything below them as `ctx` holds them; `None` when they cannot be read.
fn read_keys(keys: &[&str], ctx: &Context) -> Option<RegistryExport> {
    match ctx {
        Context::WinePrefix { prefix, .. } => {
            let text = fs::read_to_string(prefix.join("user.reg")).ok()?;
            RegFile::parse(&text)
                .and_then(|file| file.export(keys))
                .ok()
        }
        #[cfg(windows)]
        Context::WindowsNative(_) => crate::registry::windows::export(keys).ok(),
        #[cfg(not(windows))]
        Context::WindowsNative(_) => None,
        Context::Linux(_) => None,
    }
}

/// Whether an export holds keys; a failed one counts, so the backup reports the failure.
fn holds_keys<E>(export: Result<RegistryExport, E>) -> bool {
    export.map_or(true, |export| !export.keys.is_empty())
}

/// A regular file's size and mtime before the safety backup, to find it unchanged after it.
type Seen = (u64, Option<SystemTime>);

/// Whether `write` may be applied: its source is a regular file and its target is not a
/// symlink. Gives the target as [`check_target`] does, to back up.
fn check(write: &Write) -> Result<Option<Seen>, ApplyError> {
    check_source(write)?;
    check_target(write)
}

/// Whether `write`'s staged source is a regular file.
fn check_source(write: &Write) -> Result<(), ApplyError> {
    let source = fs::symlink_metadata(&write.source).map_err(apply_io(&write.source))?;
    if !source.is_file() {
        return Err(ApplyError::SourceNotAFile);
    }
    Ok(())
}

/// Whether `write`'s target is not a symlink; its size and mtime when it is an existing regular
/// file.
fn check_target(write: &Write) -> Result<Option<Seen>, ApplyError> {
    match fs::symlink_metadata(&write.target) {
        Ok(target) if target.is_symlink() => Err(ApplyError::TargetIsSymlink),
        Ok(target) => Ok((target.is_file()).then(|| (target.len(), target.modified().ok()))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(apply_io(&write.target)(err)),
    }
}

/// Whether `delete` may be deleted: its target is a regular file, or gone. Gives its size and
/// mtime when it exists, to back up it and to find it unchanged at the deletion.
fn check_delete(delete: &Delete) -> Result<Option<Seen>, ApplyError> {
    match fs::symlink_metadata(&delete.target) {
        Ok(target) if target.is_symlink() => Err(ApplyError::TargetIsSymlink),
        Ok(target) if target.is_file() => Ok(Some((target.len(), target.modified().ok()))),
        Ok(_) => Err(ApplyError::TargetNotAFile),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(apply_io(&delete.target)(err)),
    }
}

/// Deletes `delete`'s target as [`check_delete`] found it, `seen`, before the safety backup; a
/// target that did not exist then is left alone.
fn apply_delete(delete: &Delete, seen: Option<Seen>) -> Result<(), ApplyError> {
    let Some(seen) = seen else {
        return Ok(());
    };
    // Checked again: a file replaced since the safety backup has no copy in it.
    match check_delete(delete)? {
        None => Ok(()),
        Some(now) if now != seen => Err(ApplyError::ChangedSinceSafetyBackup),
        Some(_) => fs::remove_file(&delete.target).map_err(apply_io(&delete.target)),
    }
}

/// What a write of a plan does to its target, as the confirm before a restore shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteState {
    /// Nothing exists at the target.
    New,
    /// The target is a file with other contents.
    Changed,
    /// The target already holds the same bytes; it is written all the same.
    Unchanged,
    /// The target could not be read to compare it; it is written all the same.
    Unknown,
}

/// Why [`compare_writes`] finds that [`run`] would write nothing for a plan: an existing target
/// file, or file to delete, cannot be read, so the safety backup of it fails.
#[derive(Debug, thiserror::Error)]
#[error("the safety backup cannot read {path}")]
#[non_exhaustive]
pub struct UnreadableTarget {
    /// The target file.
    pub path: PathBuf,
    #[source]
    pub source: io::Error,
}

/// Compares each of `plan.writes` with its target, in order, against `listed`, the snapshot
/// `plan` was made from, by [`crate::changes::compare_file`]: the size, then the mtime, then
/// the target's SHA-256 against `listed.hashes`, or without them the mtime alone (ADR-0018,
/// ADR-0020). Reads only the targets, never the snapshot's content. The states are a snapshot
/// in time; [`run`] does not use them.
///
/// Per write, the error is the [`ApplyError`] the restore would refuse that write with: a staged
/// source that is not a regular file, a symlinked target, or an I/O error, such as a directory
/// at the target.
///
/// # Errors
/// [`UnreadableTarget`] when an existing target file, or a file of `plan.deletes`, cannot be
/// opened, as [`run`] would then write nothing at all.
pub fn compare_writes(
    plan: &RestorePlan,
    listed: &Listed,
) -> Result<Vec<Result<WriteState, ApplyError>>, UnreadableTarget> {
    for delete in &plan.deletes {
        if let Ok(Some(_)) = check_delete(delete) {
            readable(&delete.target)?;
        }
    }
    (plan.writes.iter())
        .map(|write| compare_write(write, listed))
        .collect()
}

/// Fails when the file at `path` exists but cannot be opened, as the safety backup then fails.
fn readable(path: &Path) -> Result<(), UnreadableTarget> {
    match File::open(path) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => Err(UnreadableTarget {
            path: path.to_path_buf(),
            source,
        }),
        _ => Ok(()),
    }
}

fn compare_write(
    write: &Write,
    listed: &Listed,
) -> Result<Result<WriteState, ApplyError>, UnreadableTarget> {
    let entry = match listed.source(write) {
        None => return Ok(Err(apply_io(&write.source)(io::ErrorKind::NotFound.into()))),
        Some(entry) if entry.kind != EntryKind::File => return Ok(Err(ApplyError::SourceNotAFile)),
        Some(entry) => entry,
    };
    let target_len = match check_target(write) {
        Err(err) => return Ok(Err(err)),
        Ok(target_len) => target_len,
    };
    if target_len.is_none() {
        // `check_target` also passes a target that exists but is no regular file. The rename
        // replaces anything but a directory.
        return Ok(match fs::symlink_metadata(&write.target) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(WriteState::New),
            Err(err) => Err(apply_io(&write.target)(err)),
            Ok(meta) if meta.is_dir() => {
                Err(apply_io(&write.target)(io::ErrorKind::IsADirectory.into()))
            }
            Ok(_) => Ok(WriteState::Changed),
        });
    }
    // The safety backup copies an existing target file, and fails the whole run when it cannot.
    readable(&write.target)?;
    // By the snapshot-side key, so a cross-build write finds its hash.
    let sha256 = (entry.path.strip_prefix(&format!("{FILES_DIR}/")))
        .zip(listed.hashes.as_ref())
        .and_then(|(key, hashes)| hashes.files.get(key))
        .map(|file| file.sha256.as_str());
    let modified = (fs::metadata(&write.target).and_then(|meta| meta.modified())).ok();
    Ok(Ok(
        match crate::changes::compare_file(&write.target, modified, entry, sha256) {
            FileState::Same => WriteState::Unchanged,
            FileState::Changed => WriteState::Changed,
            // `compare_file` gives no `New`; a target gone since the check is not compared.
            FileState::New | FileState::Unknown(_) => WriteState::Unknown,
        },
    ))
}

fn apply_file(write: &Write) -> Result<(), ApplyError> {
    let mut source = File::open(&write.source).map_err(apply_io(&write.source))?;
    let modified = (source.metadata())
        .and_then(|meta| meta.modified())
        .map_err(apply_io(&write.source))?;
    replace(&write.target, |file| {
        io::copy(&mut source, file)?;
        file.set_modified(modified)
    })
}

fn apply_registry(
    export: &RegistryExport,
    kept: &[String],
    ctx: &Context,
) -> Result<(), ApplyError> {
    match ctx {
        Context::WinePrefix { prefix, .. } => {
            let path = prefix.join("user.reg");
            let text = fs::read_to_string(&path).map_err(apply_io(&path))?;
            let mut file = RegFile::parse(&text).map_err(|source| ApplyError::WineRegistry {
                path: path.clone(),
                source,
            })?;
            (file.replace_subtrees(export, kept)).map_err(|source| ApplyError::WineRegistry {
                path: path.clone(),
                source,
            })?;
            replace(&path, |out| out.write_all(file.to_string().as_bytes()))
        }
        #[cfg(windows)]
        Context::WindowsNative(_) => Ok(crate::registry::windows::replace_subtrees(export, kept)?),
        _ => Err(ApplyError::NoRegistry),
    }
}

/// Writes `target` through `fill` into a new temp file beside it, then renames it over
/// `target`: a failure never leaves a half-written file, and a link at `target` is replaced,
/// not written through.
fn replace(
    target: &Path,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(), ApplyError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(apply_io(parent))?;
    }
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".salvajocs-tmp");
    let tmp = PathBuf::from(tmp);
    // A temp file an older version left read-only would fail every later restore of `target`.
    #[cfg(windows)]
    clear_read_only(&tmp);
    match fs::remove_file(&tmp) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(apply_io(&tmp)(err)),
        _ => {}
    }
    // `create_new` does not follow a link at `tmp`; the file is closed before the rename, which
    // Windows needs, and synced so a crash cannot leave the renamed file empty.
    let written = File::create_new(&tmp).and_then(|mut file| {
        fill(&mut file)?;
        // A new file gets the umask's mode; the file it replaces keeps its own. Best effort:
        // FUSE, CIFS and exFAT mounts refuse chmod, and the save is worth more than its mode.
        if let Ok(existing) = fs::symlink_metadata(target)
            && existing.is_file()
        {
            let _ = file.set_permissions(existing.permissions());
        }
        file.sync_all()
    });
    let result = written.and_then(|()| fs::rename(&tmp, target));
    if result.is_err() {
        // Best effort: the write's own error is the one to report.
        #[cfg(windows)]
        clear_read_only(&tmp);
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(apply_io(target))
}

/// Clears the read-only attribute of `path`, which Windows refuses to delete a file with; the
/// temp file in [`replace`] gets it from a read-only target.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_read_only(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(false);
        let _ = fs::set_permissions(path, permissions);
    }
}

#[cfg(test)]
mod tests;
