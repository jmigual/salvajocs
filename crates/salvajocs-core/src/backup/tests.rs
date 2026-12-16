use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use super::*;
use crate::changes::Mapper;
use crate::config::{AppConfig, PasswordMode};
use crate::layout::{Base, Context, LinuxFolders, PrefixOrigin, Root, RootKind};
use crate::manifest::{CustomGame, GameEntry, Integration, Manifest, Pair, parse_yaml};
use crate::registry::{HKCU, RegData, RegValue};
use crate::scan::{Environment, FoundFile, scan};
use crate::storage::{Compression, RepoLocation};

/// Writes `contents` to `path`, creating its parent directories.
fn write(path: &Path, contents: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
    path.to_path_buf()
}

fn found(base: Base, tail: &str, real: &Path) -> FoundFile {
    FoundFile {
        base,
        tail: tail.into(),
        real: real.to_path_buf(),
        size: fs::metadata(real).unwrap().len(),
        modified: fs::metadata(real).unwrap().modified().ok(),
    }
}

fn game(title: &str, files: Vec<FoundFile>) -> GameScan {
    GameScan {
        title: title.into(),
        files,
        roots: vec![],
        registry_keys: vec![],
        registry_source: None,
        prefixes: Vec::new(),
        prefix_origin: None,
        unreadable: vec![],
        selection: BTreeMap::new(),
    }
}

/// An export of `HKCU\Software\Foo` holding one string value `v`.
fn registry(value: &str) -> RegistryExport {
    let mut export = RegistryExport::default();
    export.keys.insert(
        format!("{HKCU}\\Software\\Foo"),
        vec![RegValue {
            name: "v".into(),
            data: RegData::Sz(value.into()),
        }],
    );
    export
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_mtime(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn slug_is_stable() {
    // Hashes checked against an independent FNV-1a 32 (`foobar` is a published test vector).
    for (title, expected) in [
        ("foobar", "foobar-bf9cf968"),
        ("Hollow Knight", "hollow-knight-827f414b"),
        (
            "The Witcher 3: Wild Hunt",
            "the-witcher-3-wild-hunt-0ec1fc28",
        ),
        ("Title, with comma: ünï", "title-with-comma-n-883363e5"),
        ("東方", "035ad832"),
        (
            "A Very Long Game Title That Goes On And On Beyond Forty",
            "a-very-long-game-title-that-goes-on-and-5ccc6819",
        ),
        (
            "Abcdefghijklmnopqrstuvwxyz abcdefghijkl nop",
            "abcdefghijklmnopqrstuvwxyz-abcdefghijkl-9e646b8f",
        ),
    ] {
        assert_eq!(slug(title), expected, "{title}");
    }
}

#[test]
fn stage_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/Roaming/Foo/save.dat"), "save");
    let ini = write(&tmp.path().join("src/config/Foo/settings.ini"), "ini");
    let mut scan = game(
        "Foo: The Game",
        vec![
            found(Base::WinAppData, "Foo/save.dat", &save),
            found(Base::XdgConfig, "Foo/settings.ini", &ini),
        ],
    );
    scan.roots = vec![
        (Base::WinAppData, "Foo".into()),
        (Base::XdgConfig, "Foo".into()),
    ];
    let stage_dir = tmp.path().join("stage/foo");
    stage(&scan, &registry("a"), &stage_dir).unwrap();

    let staged_save = stage_dir.join("files/WinAppData/Foo/save.dat");
    assert_eq!(fs::read_to_string(&staged_save).unwrap(), "save");
    assert_eq!(mtime(&staged_save), mtime(&save));
    let staged_ini = stage_dir.join("files/XdgConfig/Foo/settings.ini");
    assert_eq!(fs::read_to_string(&staged_ini).unwrap(), "ini");
    let meta: SnapshotMeta =
        serde_json::from_slice(&fs::read(stage_dir.join(META_FILE)).unwrap()).unwrap();
    assert_eq!(
        meta,
        SnapshotMeta {
            format: SNAPSHOT_FORMAT,
            title: scan.title.clone(),
            roots: scan.roots.clone(),
            prefix: None,
        }
    );
    let staged_registry: RegistryExport =
        serde_json::from_slice(&fs::read(stage_dir.join(REGISTRY_FILE)).unwrap()).unwrap();
    assert_eq!(staged_registry, registry("a"));

    let empty_dir = tmp.path().join("stage/bar");
    stage(&game("Bar", vec![]), &RegistryExport::default(), &empty_dir).unwrap();
    assert!(empty_dir.join(META_FILE).is_file());
    assert!(!empty_dir.join(REGISTRY_FILE).exists());
}

#[test]
fn restage_unchanged_keeps_inode_and_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/save.dat"), "save");
    let scan = game("Foo", vec![found(Base::WinAppData, "Foo/save.dat", &save)]);
    let stage_dir = tmp.path().join("stage");
    stage(&scan, &registry("a"), &stage_dir).unwrap();
    let staged = stage_dir.join("files/WinAppData/Foo/save.dat");
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&staged).unwrap());

    // Same size and mtime with other bytes: only a copy would bring "save" back.
    write(&staged, "SAVE");
    set_mtime(&staged, mtime(&save));
    // An old mtime on the metadata files: any rewrite would move it to now.
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    set_mtime(&stage_dir.join(META_FILE), old);
    set_mtime(&stage_dir.join(REGISTRY_FILE), old);
    stage(&scan, &registry("a"), &stage_dir).unwrap();

    assert_eq!(fs::read_to_string(&staged).unwrap(), "SAVE");
    assert_eq!(mtime(&staged), mtime(&save));
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(&staged).unwrap()),
        inode
    );
    assert_eq!(mtime(&stage_dir.join(META_FILE)), old);
    assert_eq!(mtime(&stage_dir.join(REGISTRY_FILE)), old);

    // The same mtime with another size is a change.
    write(&staged, "sav");
    set_mtime(&staged, mtime(&save));
    stage(&scan, &registry("a"), &stage_dir).unwrap();
    assert_eq!(fs::read_to_string(&staged).unwrap(), "save");

    // A new mtime alone, same size, is a change.
    let touched = mtime(&save) + Duration::from_secs(10);
    set_mtime(&save, touched);
    stage(&scan, &registry("a"), &stage_dir).unwrap();
    assert_eq!(fs::read_to_string(&staged).unwrap(), "save");
    assert_eq!(mtime(&staged), touched);
}

#[test]
fn restage_removes_deleted_source() {
    let tmp = tempfile::tempdir().unwrap();
    let kept = write(&tmp.path().join("src/a.sav"), "a");
    let gone = write(&tmp.path().join("src/sub/b.sav"), "b");
    let stage_dir = tmp.path().join("stage");
    let both = game(
        "Foo",
        vec![
            found(Base::WinAppData, "Foo/a.sav", &kept),
            found(Base::WinAppData, "Foo/sub/b.sav", &gone),
        ],
    );
    stage(&both, &registry("a"), &stage_dir).unwrap();
    assert!(stage_dir.join("files/WinAppData/Foo/sub/b.sav").is_file());

    fs::remove_file(&gone).unwrap();
    let one = game("Foo", vec![found(Base::WinAppData, "Foo/a.sav", &kept)]);
    stage(&one, &RegistryExport::default(), &stage_dir).unwrap();

    let foo = stage_dir.join("files/WinAppData/Foo");
    assert_eq!(fs::read_to_string(foo.join("a.sav")).unwrap(), "a");
    assert!(!foo.join("sub").exists());
    assert!(!stage_dir.join(REGISTRY_FILE).exists());
    assert_eq!(fs::read_to_string(&kept).unwrap(), "a");
}

#[test]
fn restage_keeps_copies_when_source_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let changed = write(&tmp.path().join("src/a.sav"), "a");
    let hidden = write(&tmp.path().join("src/sub/b.sav"), "b");
    let stage_dir = tmp.path().join("stage");
    let both = game(
        "Foo",
        vec![
            found(Base::WinAppData, "Foo/a.sav", &changed),
            found(Base::WinAppData, "Foo/sub/b.sav", &hidden),
        ],
    );
    stage(&both, &registry("a"), &stage_dir).unwrap();

    write(&changed, "a, longer");
    let mut partial = game("Foo", vec![found(Base::WinAppData, "Foo/a.sav", &changed)]);
    partial.unreadable = vec![tmp.path().join("src/sub")];
    stage(&partial, &RegistryExport::default(), &stage_dir).unwrap();

    let foo = stage_dir.join("files/WinAppData/Foo");
    assert_eq!(fs::read_to_string(foo.join("a.sav")).unwrap(), "a, longer");
    assert_eq!(fs::read_to_string(foo.join("sub/b.sav")).unwrap(), "b");
    assert!(stage_dir.join(REGISTRY_FILE).is_file());

    // The same scan without the read error removes them.
    partial.unreadable.clear();
    stage(&partial, &RegistryExport::default(), &stage_dir).unwrap();
    assert!(!foo.join("sub").exists());
    assert!(!stage_dir.join(REGISTRY_FILE).exists());
}

#[test]
fn restage_skips_file_deleted_since_scan() {
    let tmp = tempfile::tempdir().unwrap();
    let kept = write(&tmp.path().join("src/a.sav"), "a");
    let gone = write(&tmp.path().join("src/sub/b.sav"), "b");
    let mut scan = game(
        "Foo",
        vec![
            found(Base::WinAppData, "Foo/a.sav", &kept),
            found(Base::WinAppData, "Foo/sub/b.sav", &gone),
        ],
    );
    let stage_dir = tmp.path().join("stage");
    let foo = stage_dir.join("files/WinAppData/Foo");
    fs::remove_file(&gone).unwrap();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert!(foo.join("a.sav").is_file());
    assert!(!foo.join("sub").exists());

    // With a read error the copy staged earlier is kept.
    write(&gone, "b");
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    fs::remove_file(&gone).unwrap();
    scan.unreadable = vec![tmp.path().join("other")];
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(fs::read_to_string(foo.join("sub/b.sav")).unwrap(), "b");

    // Without one it is removed like any source that is gone.
    scan.unreadable.clear();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert!(!foo.join("sub").exists());
    assert_eq!(fs::read_to_string(foo.join("a.sav")).unwrap(), "a");
}

#[cfg(unix)]
#[test]
fn restage_replaces_a_link_at_the_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/save.dat"), "save");
    let scan = game("Foo", vec![found(Base::WinAppData, "Foo/save.dat", &save)]);
    let stage_dir = tmp.path().join("stage");
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    let staged = stage_dir.join("files/WinAppData/Foo/save.dat");
    let outside = write(&tmp.path().join("outside.txt"), "outside");
    fs::remove_file(&staged).unwrap();
    std::os::unix::fs::symlink(&outside, &staged).unwrap();

    write(&save, "changed");
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert!(fs::symlink_metadata(&staged).unwrap().is_file());
    assert_eq!(fs::read_to_string(&staged).unwrap(), "changed");
}

#[test]
fn stage_rejects_unsafe_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/save.dat"), "save");
    let stage_dir = tmp.path().join("stage");
    let scan = game("Foo", vec![found(Base::WinAppData, "Foo/save.dat", &save)]);
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();

    for tail in ["../x", "Foo/../../x", "../../../x"] {
        // Without the good file: had the tail been checked after the removal pass, it would be gone.
        let bad = game("Foo", vec![found(Base::WinAppData, tail, &save)]);
        assert!(matches!(
            stage(&bad, &RegistryExport::default(), &stage_dir),
            Err(BackupError::UnsafeTail(_))
        ));
    }
    assert!(stage_dir.join("files/WinAppData/Foo/save.dat").is_file());
    assert!(!stage_dir.join("files/x").exists());
    assert!(!tmp.path().join("x").exists());
}

#[cfg(unix)]
#[test]
fn restage_removes_a_link_without_following_it() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/save.dat"), "save");
    let scan = game("Foo", vec![found(Base::WinAppData, "Foo/save.dat", &save)]);
    let stage_dir = tmp.path().join("stage");
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    let target = write(&tmp.path().join("elsewhere/keep.txt"), "keep");
    let link = stage_dir.join("files/WinAppData/link");
    std::os::unix::fs::symlink(target.parent().unwrap(), &link).unwrap();

    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert!(fs::symlink_metadata(&link).is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

fn staged_meta(stage_dir: &Path) -> SnapshotMeta {
    serde_json::from_slice(&fs::read(stage_dir.join(META_FILE)).unwrap()).unwrap()
}

#[test]
fn restage_keeps_recorded_roots_when_source_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let stage_dir = tmp.path().join("stage");
    let a = (Base::WinAppData, "A".to_string());
    let b = (Base::WinDocuments, "B".to_string());
    let mut scan = game("Foo", vec![]);
    scan.roots = vec![a.clone(), b.clone()];
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();

    // B's files were all unreadable, so the scan did not record B.
    scan.roots = vec![a.clone()];
    scan.unreadable = vec![tmp.path().join("B")];
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(staged_meta(&stage_dir).roots, [a.clone(), b.clone()]);
    let bytes = fs::read(stage_dir.join(META_FILE)).unwrap();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(fs::read(stage_dir.join(META_FILE)).unwrap(), bytes);

    scan.unreadable.clear();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(staged_meta(&stage_dir).roots, [a]);

    write(&stage_dir.join(META_FILE), "not json");
    scan.unreadable = vec![tmp.path().join("B")];
    assert!(matches!(
        stage(&scan, &RegistryExport::default(), &stage_dir),
        Err(BackupError::Meta { .. })
    ));
}

#[test]
fn meta_sha256_is_the_hash_stage_lists_unless_a_path_was_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut scan = game("Foo", vec![]);
    scan.roots = vec![(Base::WinAppData, "A".to_string())];
    scan.prefix_origin = Some(PrefixOrigin::Proton(70));
    let staged = stage(&scan, &RegistryExport::default(), tmp.path()).unwrap();
    assert_eq!(meta_sha256(&scan), Some(staged.meta));
    scan.unreadable = vec![tmp.path().join("B")];
    assert_eq!(meta_sha256(&scan), None);
}

fn init_repo(root: &Path) -> Storage {
    let location = RepoLocation {
        repository: root.join("repo").to_str().unwrap().into(),
        options: BTreeMap::new(),
    };
    Storage::init(&location, "", Compression::Default).unwrap()
}

/// A game with one save file `<title>.sav` holding `contents` under `root/src`.
fn game_with_save(root: &Path, title: &str, contents: &str) -> GameScan {
    let real = write(&root.join("src").join(format!("{title}.sav")), contents);
    game(title, vec![found(Base::WinAppData, "Game/save.sav", &real)])
}

/// The new snapshot of each game, `None` when none was written; panics on a failed game.
fn written(outcomes: &[GameBackup]) -> Vec<Option<SnapshotInfo>> {
    outcomes
        .iter()
        .map(|outcome| match outcome.result.as_ref().unwrap() {
            Stored::New(snapshot) => Some(snapshot.clone()),
            _ => None,
        })
        .collect()
}

fn user_reg(prefix: &Path, value: &str) {
    write(
        &prefix.join("user.reg"),
        &format!("WINE REGISTRY Version 2\n\n[Software\\\\Foo] 1\n#time=0\n\"v\"=\"{value}\"\n"),
    );
}

/// The hash list of `stage_dir`, read from disk, to check the staged `hashes.json` against.
fn rehash(stage_dir: &Path) -> Hashes {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, FileHash>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let key = format!("{prefix}{}", entry.file_name().to_str().unwrap());
            if entry.file_type().unwrap().is_dir() {
                walk(&entry.path(), &format!("{key}/"), out);
            } else {
                let file = FileHash {
                    sha256: sha256(&entry.path()).unwrap(),
                    size: fs::symlink_metadata(entry.path()).unwrap().len(),
                    modified: mtime(&entry.path())
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .ok(),
                };
                out.insert(key, file);
            }
        }
    }
    let mut files = BTreeMap::new();
    let files_dir = stage_dir.join(FILES_DIR);
    if files_dir.exists() {
        walk(&files_dir, "", &mut files);
    }
    Hashes {
        format: HASHES_FORMAT,
        meta: sha256(&stage_dir.join(META_FILE)).unwrap(),
        registry: sha256(&stage_dir.join(REGISTRY_FILE)),
        files,
        selection: BTreeMap::new(),
    }
}

/// The SHA-256 of the file at `path` in hex, `None` when there is none.
fn sha256(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// The staged `hashes.json` of `stage_dir`.
fn hash_list(stage_dir: &Path) -> Hashes {
    Hashes::from_json(&fs::read(stage_dir.join(HASHES_FILE)).unwrap()).unwrap()
}

#[test]
fn the_hash_list_follows_every_restage() {
    let tmp = tempfile::tempdir().unwrap();
    let save = write(&tmp.path().join("src/save.dat"), "save");
    let other = write(&tmp.path().join("src/sub/other.dat"), "other");
    let scan = game(
        "Foo",
        vec![
            found(Base::WinAppData, "Foo/save.dat", &save),
            found(Base::WinAppData, "Foo/sub/other.dat", &other),
        ],
    );
    let stage_dir = tmp.path().join("stage");
    let hashes_file = stage_dir.join(HASHES_FILE);
    let restage = || {
        let hashes = stage(&scan, &registry("a"), &stage_dir).unwrap();
        assert_eq!(hashes, rehash(&stage_dir));
        assert_eq!(hash_list(&stage_dir), hashes);
        hashes
    };
    let first = restage();
    assert_eq!(
        first.files.keys().collect::<Vec<_>>(),
        ["WinAppData/Foo/save.dat", "WinAppData/Foo/sub/other.dat"]
    );
    assert!(first.registry.is_some());

    // Unchanged: the list keeps its mtime, so rustic still sees an unchanged tree.
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    set_mtime(&hashes_file, old);
    assert_eq!(restage(), first);
    assert_eq!(mtime(&hashes_file), old);

    // Changed bytes, then the same bytes with a new mtime.
    write(&save, "saved again");
    let changed = restage();
    assert_ne!(changed, first);
    set_mtime(&save, mtime(&save) + Duration::from_secs(10));
    let touched = restage();
    assert!(touched.same_content(&changed));

    // A lost list is rebuilt by reading the staged files.
    fs::remove_file(&hashes_file).unwrap();
    assert_eq!(restage(), touched);

    // An entry that no longer matches its staged file's mtime, as an older version that copied
    // without updating the list leaves it, is read again.
    let mut stale = touched.clone();
    let entry = stale.files.get_mut("WinAppData/Foo/save.dat").unwrap();
    entry.sha256 = "0".repeat(64);
    entry.modified = Some(Duration::from_secs(1));
    fs::write(&hashes_file, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert_eq!(restage(), touched);
}

#[test]
fn the_hash_list_keeps_files_staged_while_the_source_is_unreadable() {
    let tmp = tempfile::tempdir().unwrap();
    let kept = write(&tmp.path().join("src/a.sav"), "a");
    let hidden = write(&tmp.path().join("src/sub/b.sav"), "b");
    let stage_dir = tmp.path().join("stage");
    let both = game(
        "Foo",
        vec![
            found(Base::WinAppData, "Foo/a.sav", &kept),
            found(Base::WinAppData, "Foo/sub/b.sav", &hidden),
        ],
    );
    stage(&both, &RegistryExport::default(), &stage_dir).unwrap();

    let mut partial = game("Foo", vec![found(Base::WinAppData, "Foo/a.sav", &kept)]);
    partial.unreadable = vec![tmp.path().join("src/sub")];
    let hashes = stage(&partial, &RegistryExport::default(), &stage_dir).unwrap();
    assert!(hashes.files.contains_key("WinAppData/Foo/sub/b.sav"));
    assert_eq!(hashes, rehash(&stage_dir));
    assert_eq!(hashes.registry, None);
}

#[test]
fn a_backup_stores_the_hash_list() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let stage_root = tmp.path().join("stage");
    let outcomes = backup_by_state(&mut storage, &games, &stage_root, &mapper(), &[]);
    let info = written(&outcomes)[0].clone().unwrap();
    let slug = slug("Foo");
    let stored = storage
        .read_file_if_present(
            &info.id,
            &format!("/salvajocs/{slug}/{HASHES_FILE}"),
            u64::MAX,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        Hashes::from_json(&stored),
        Some(hash_list(&stage_root.join(slug)))
    );
}

#[test]
fn backup_creates_tagged_labelled_snapshot_per_game() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [
        game_with_save(tmp.path(), "Foo, Part 1: ünï", "foo"),
        game_with_save(tmp.path(), "Bar", "bar"),
    ];
    let stage_root = tmp.path().join("stage");
    let mut seen = Vec::new();
    let (mapper, bases, back_up_anyway) = (mapper(), Bases::default(), BTreeSet::new());
    let by_state = ByState {
        mapper: &mapper,
        bases: &bases,
        scope: "repo",
        back_up_anyway: &back_up_anyway,
    };
    let outcomes = backup_games(
        &mut storage,
        &games,
        &stage_root,
        &["extra"],
        Some(&by_state),
        |step| {
            seen.push(match step {
                Step::Compare(game) => format!("compare {}", game.title),
                Step::Store(game) => format!("store {}", game.title),
                Step::Done(backup) => format!("done {}", backup.title),
            });
        },
    )
    .unwrap();

    assert_eq!(
        seen,
        [
            "compare Foo, Part 1: ünï",
            "compare Bar",
            "store Foo, Part 1: ünï",
            "done Foo, Part 1: ünï",
            "store Bar",
            "done Bar",
        ]
    );
    for (game, outcome) in games.iter().zip(&outcomes) {
        let slug = slug(&game.title);
        assert_eq!((&outcome.title, &outcome.slug), (&game.title, &slug));
        let Ok(Stored::New(info)) = &outcome.result else {
            panic!("{outcome:?}");
        };
        assert_eq!(info.label, game.title);
        let mut tags = info.tags.clone();
        tags.sort();
        assert_eq!(tags, ["extra", &format!("game:{slug}"), "salvajocs"]);

        let restored = tmp.path().join("restored").join(&slug);
        storage
            .restore_path(&info.id, &format!("/salvajocs/{slug}"), &restored)
            .unwrap();
        let meta: SnapshotMeta =
            serde_json::from_slice(&fs::read(restored.join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta.title, game.title);
        assert!(restored.join("files/WinAppData/Game/save.sav").is_file());
    }
    assert_eq!(storage.snapshots("salvajocs").unwrap().len(), 2);
}

/// Backs up two new games, cancelling at the step `cancel_at` accepts. Returns the titles done
/// and how many snapshots the repository then holds.
fn cancelled_backup(cancel_at: impl Fn(&Step) -> bool) -> (Vec<String>, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [
        game_with_save(tmp.path(), "Foo", "foo"),
        game_with_save(tmp.path(), "Bar", "bar"),
    ];
    let monitor = Monitor::default();
    storage.watch(Some(monitor.clone()));
    let stage_root = tmp.path().join("stage");
    let outcomes = backup_games(&mut storage, &games, &stage_root, &[], None, |step| {
        if cancel_at(&step) {
            monitor.cancel();
        }
    })
    .unwrap();
    storage.watch(None);
    let titles = (outcomes.iter())
        .map(|outcome| {
            assert!(matches!(outcome.result, Ok(Stored::New(_))), "{outcome:?}");
            outcome.title.clone()
        })
        .collect();
    (titles, storage.snapshots("salvajocs").unwrap().len())
}

#[test]
fn a_cancelled_backup_keeps_the_games_done_and_writes_no_other() {
    let none = Vec::<String>::new();
    let at_compare = cancelled_backup(|step| matches!(step, Step::Compare(g) if g.title == "Bar"));
    assert_eq!(at_compare, (none.clone(), 0));
    let at_first = cancelled_backup(|step| matches!(step, Step::Store(g) if g.title == "Foo"));
    assert_eq!(at_first, (none, 0));
    let at_second = cancelled_backup(|step| matches!(step, Step::Store(g) if g.title == "Bar"));
    assert_eq!(at_second, (vec!["Foo".to_owned()], 1));
    let after_first = cancelled_backup(|step| matches!(step, Step::Done(b) if b.title == "Foo"));
    assert_eq!(after_first, (vec!["Foo".to_owned()], 1));
}

#[test]
fn the_monitor_counts_the_bytes_of_the_game_being_stored() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let monitor = Monitor::default();
    storage.watch(Some(monitor.clone()));
    let stage_root = tmp.path().join("stage");
    backup_games(&mut storage, &games, &stage_root, &[], None, |_| {}).unwrap();
    let activity = monitor.activity();
    assert!(activity.total > 0);
    assert_eq!(
        (activity.read, activity.uploading),
        (activity.total, 0),
        "{activity:?}"
    );
}

#[test]
fn unchanged_game_makes_no_new_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [
        game_with_save(tmp.path(), "Foo", "foo"),
        game_with_save(tmp.path(), "Bar", "bar"),
    ];
    let stage_root = tmp.path().join("stage");
    let run = |storage: &mut Storage| {
        written(&backup_by_state(
            storage,
            &games,
            &stage_root,
            &mapper(),
            &[],
        ))
    };

    assert!(run(&mut storage).iter().all(Option::is_some));
    assert_eq!(run(&mut storage), [None, None]);
    write(&games[0].files[0].real, "foo, changed");
    let third = run(&mut storage);
    assert!(third[0].is_some());
    assert_eq!(third[1], None);
    assert_eq!(storage.snapshots("salvajocs").unwrap().len(), 3);
}

#[test]
fn a_scanned_registry_tells_what_stage_lists() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().join("prefix");
    user_reg(&prefix, "one");
    let mut scan = game("Foo", vec![]);
    // The second key is absent, as many a manifest's are.
    scan.registry_keys = ["Foo", "Absent"]
        .map(|key| format!("{HKCU}\\Software\\{key}"))
        .into();
    scan.registry_source = Some(RegistrySource::WinePrefix(prefix.clone()));
    let staged = stage_game(&scan, &tmp.path().join("stage")).unwrap();
    assert!(staged.registry.is_some());
    let same = |scan: &GameScan| ScannedRegistry::read(scan).same_extras(scan, &staged);
    assert_eq!(same(&scan), Some(true));

    // Read with both keys, then backed up without the first.
    let registry = ScannedRegistry::read(&scan);
    let mut unticked = scan.clone();
    unticked.registry_keys.remove(0);
    assert_eq!(registry.same_extras(&unticked, &staged), Some(false));

    user_reg(&prefix, "two");
    assert_eq!(same(&scan), Some(false));
    fs::remove_file(prefix.join("user.reg")).unwrap();
    assert_eq!(same(&scan), None);
}

#[test]
fn registry_exported_from_recorded_source() {
    let tmp = tempfile::tempdir().unwrap();
    let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
    user_reg(&first, "first");
    user_reg(&second, "second");
    let mut scan = game("Foo", vec![]);
    scan.registry_keys = vec![format!("{HKCU}\\Software\\Foo")];
    scan.registry_source = Some(RegistrySource::WinePrefix(second.clone()));
    // Changed after the scan: the backup reads the source again.
    user_reg(&second, "fresh");
    let mut storage = init_repo(tmp.path());
    let stage_root = tmp.path().join("stage");
    let games = [scan];

    let outcomes = backup_by_state(&mut storage, &games, &stage_root, &mapper(), &[]);
    assert!(written(&outcomes)[0].is_some());
    let registry_file = stage_root.join(slug("Foo")).join(REGISTRY_FILE);
    let staged: RegistryExport =
        serde_json::from_slice(&fs::read(&registry_file).unwrap()).unwrap();
    assert_eq!(staged, registry("fresh"));

    // The keys are gone from the source: the export is empty and `registry.json` is dropped.
    write(&second.join("user.reg"), "WINE REGISTRY Version 2\n");
    let outcomes = backup_by_state(&mut storage, &games, &stage_root, &mapper(), &[]);
    assert!(written(&outcomes)[0].is_some());
    assert!(!registry_file.exists());
}

#[cfg(windows)]
#[test]
fn registry_exported_from_recorded_windows_source() {
    /// Deletes the test key on drop, also when the test fails.
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // Best effort: a panic here would hide the test failure.
            let _ = windows_registry::CURRENT_USER.remove_tree(&self.0);
        }
    }
    // A sibling of the `registry::windows` test keys, never below one they replace.
    let relative = format!("Software\\salvajocs-test-backup-{}", std::process::id());
    let _cleanup = Cleanup(relative.clone());
    let key = format!("{HKCU}\\{relative}");
    let mut live = RegistryExport::default();
    live.keys.insert(
        key.clone(),
        vec![RegValue {
            name: "v".into(),
            data: RegData::Sz("live".into()),
        }],
    );
    crate::registry::windows::replace_subtrees(&live, &[]).unwrap();
    let mut scan = game("Foo", vec![]);
    scan.registry_keys = vec![key];
    scan.registry_source = Some(RegistrySource::Windows);
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let stage_root = tmp.path().join("stage");

    let outcomes = backup_by_state(&mut storage, &[scan], &stage_root, &mapper(), &[]);
    assert!(written(&outcomes)[0].is_some());
    let registry_file = stage_root.join(slug("Foo")).join(REGISTRY_FILE);
    let staged: RegistryExport = serde_json::from_slice(&fs::read(registry_file).unwrap()).unwrap();
    assert_eq!(staged, live);
}

#[test]
fn failed_game_does_not_stop_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let mut broken = game("Broken", vec![]);
    broken.registry_keys = vec![format!("{HKCU}\\Software\\Foo")];
    broken.registry_source = Some(RegistrySource::WinePrefix(tmp.path().join("no-prefix")));
    let games = [broken, game_with_save(tmp.path(), "Fine", "fine")];
    let mut storage = init_repo(tmp.path());

    let outcomes = backup_by_state(
        &mut storage,
        &games,
        &tmp.path().join("stage"),
        &mapper(),
        &[],
    );
    assert!(matches!(outcomes[0].result, Err(BackupError::Io { .. })));
    assert!(matches!(outcomes[1].result, Ok(Stored::New(_))));

    // Off Windows a live-registry source cannot be read, which is an error, not an empty export.
    #[cfg(not(windows))]
    {
        let mut windows = game("Windows", vec![]);
        windows.registry_source = Some(RegistrySource::Windows);
        let outcomes = backup_by_state(
            &mut storage,
            &[windows],
            &tmp.path().join("stage"),
            &mapper(),
            &[],
        );
        assert!(matches!(
            outcomes[0].result,
            Err(BackupError::NoWindowsRegistry)
        ));
    }
}

/// The same repository as [`init_repo`] at `root`, writing snapshots as `host`.
fn open_as(root: &Path, host: &str) -> Storage {
    let location = RepoLocation {
        repository: root.join("repo").to_str().unwrap().into(),
        options: BTreeMap::new(),
    };
    let mut storage = Storage::open(&location, "").unwrap();
    storage.set_host(host);
    storage
}

/// Gives `path` the mtime `secs` after the epoch, keeping its bytes.
fn touch(path: &Path, secs: u64) {
    set_mtime(path, SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
}

/// A mapper with no manifest, custom games or native folders, so it maps nothing.
fn mapper() -> Mapper<'static> {
    static MANIFEST: LazyLock<Manifest> = LazyLock::new(Manifest::default);
    static CONFIG: LazyLock<AppConfig> =
        LazyLock::new(|| AppConfig::new("/repo".into(), PasswordMode::None));
    static ENV: LazyLock<Environment> = LazyLock::new(Environment::default);
    Mapper::new(&MANIFEST, &CONFIG, &ENV)
}

/// Backs up `games` by their state on this PC, staged below `stage_root`, as the app does: with
/// the bases recorded in `stage_root`'s sibling `<name>.bases`, which each outcome's base then
/// updates, and the slugs `back_up_anyway`. So each stage root is one PC.
fn backup_by_state(
    storage: &mut Storage,
    games: &[GameScan],
    stage_root: &Path,
    mapper: &Mapper,
    back_up_anyway: &[&str],
) -> Vec<GameBackup> {
    let dir = stage_root.with_extension("bases");
    let bases = sync::load(&dir);
    let back_up_anyway = back_up_anyway.iter().map(|&slug| slug.to_owned()).collect();
    let by_state = ByState {
        mapper,
        bases: &bases,
        scope: "repo",
        back_up_anyway: &back_up_anyway,
    };
    let outcomes = backup_games(storage, games, stage_root, &[], Some(&by_state), |_| {}).unwrap();
    let updates =
        (outcomes.iter()).filter_map(|outcome| Some((outcome.slug.clone(), outcome.base.clone()?)));
    sync::record(&dir, "repo", updates).unwrap();
    outcomes
}

/// What one backup of the single game in `games` stored, staged below `root/<stage>`: by its
/// state with `mapper` ([`backup_by_state`]), else as the safety backup.
fn stored(
    storage: &mut Storage,
    root: &Path,
    stage: &str,
    games: &[GameScan],
    mapper: Option<&Mapper>,
) -> Stored {
    let stage_root = root.join(stage);
    let mut outcomes = match mapper {
        Some(mapper) => backup_by_state(storage, games, &stage_root, mapper, &[]),
        None => backup_games(storage, games, &stage_root, &[], None, |_| {}).unwrap(),
    };
    outcomes.remove(0).result.unwrap()
}

#[test]
fn a_game_equal_to_another_hosts_newest_makes_no_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let Stored::New(theirs) = stored(&mut there, tmp.path(), "there", &games, Some(&mapper()))
    else {
        panic!("the first backup is written");
    };
    // Another machine's copy of the same save has another mtime, so its content is compared.
    touch(&games[0].files[0].real, 1_000_000);

    let stage_root = tmp.path().join("here");
    let outcomes = backup_by_state(&mut here, &games, &stage_root, &mapper(), &[]);
    let elsewhere = Some(theirs.clone());
    let outcome = outcomes[0].result.as_ref().unwrap();
    assert_eq!(outcome, &Stored::UpToDate { elsewhere });
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 1);
    // This PC now syncs with the newest.
    let staged = hash_list(&stage_root.join(slug("Foo")));
    let base = sync::Base::new(theirs.id, Some(staged));
    assert_eq!(outcomes[0].base, Some(base));
    // The safety backup keeps rustic's rule alone, so it stores this machine's own snapshot.
    let outcome = stored(&mut here, tmp.path(), "here", &games, None);
    assert!(matches!(outcome, Stored::New(_)), "{outcome:?}");
}

#[test]
fn a_snapshot_without_a_hash_list_is_never_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    // As 0.5.0 stored it: the same staged files without `hashes.json`.
    let old_stage = tmp.path().join("old");
    stage(&games[0], &RegistryExport::default(), &old_stage).unwrap();
    fs::remove_file(old_stage.join(HASHES_FILE)).unwrap();
    let slug = slug("Foo");
    let tags = ["salvajocs", &format!("game:{slug}")];
    let as_path = format!("/salvajocs/{slug}");
    there
        .backup_dir(&old_stage, &as_path, &tags, "Foo", true)
        .unwrap();

    let outcome = stored(&mut here, tmp.path(), "here", &games, Some(&mapper()));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

/// Stores `stage_dir` as it is as the game `title`'s snapshot, as an older version or a damaged
/// repository leaves it.
fn store_staged(storage: &mut Storage, stage_dir: &Path, title: &str) {
    let slug = slug(title);
    let tags = ["salvajocs", &format!("game:{slug}")];
    let as_path = format!("/salvajocs/{slug}");
    storage
        .backup_dir(stage_dir, &as_path, &tags, title, true)
        .unwrap()
        .unwrap();
}

#[test]
fn a_corrupt_hash_list_is_never_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = tmp.path().join("theirs");
    stage(&games[0], &RegistryExport::default(), &theirs).unwrap();
    fs::write(theirs.join(HASHES_FILE), "not json").unwrap();
    store_staged(&mut there, &theirs, "Foo");

    let outcome = stored(&mut here, tmp.path(), "here", &games, Some(&mapper()));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

#[test]
fn a_hash_list_that_disagrees_with_its_snapshot_is_never_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = tmp.path().join("theirs");
    stage(&games[0], &RegistryExport::default(), &theirs).unwrap();
    // As 0.5.0 restages a changed save of the same size: the list still describes "foo".
    let staged = theirs.join("files/WinAppData/Game/save.sav");
    fs::write(&staged, "bar").unwrap();
    touch(&staged, 2_000_000);
    store_staged(&mut there, &theirs, "Foo");

    let outcome = stored(&mut here, tmp.path(), "here", &games, Some(&mapper()));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

#[test]
fn other_roots_with_the_same_files_are_not_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let mut theirs = mine.clone();
    theirs[0].roots = vec![(Base::WinAppData, "Game".into())];
    stored(&mut there, tmp.path(), "there", &theirs, Some(&mapper()));

    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

/// `game_with_save` of `title`, found in the bottle `bottle`.
fn in_bottle(root: &Path, title: &str, bottle: &str) -> GameScan {
    let mut game = game_with_save(root, title, "foo");
    game.prefix_origin = Some(PrefixOrigin::Bottles(bottle.into()));
    game
}

#[test]
fn unchanged_game_from_the_same_prefix_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [in_bottle(tmp.path(), "Foo", "Generic-Game")];

    let first = stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper()));
    assert!(matches!(first, Stored::New(_)), "{first:?}");
    let second = stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper()));
    assert_eq!(second, Stored::UpToDate { elsewhere: None });
}

#[test]
fn meta_gaining_a_prefix_backs_up_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    // Staged and stored by a version that records no prefix.
    let old = [game_with_save(tmp.path(), "Foo", "foo")];
    stored(&mut storage, tmp.path(), "stage", &old, Some(&mapper()));
    let games = [in_bottle(tmp.path(), "Foo", "Generic-Game")];

    let first = stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper()));
    assert!(matches!(first, Stored::New(_)), "{first:?}");
    let second = stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper()));
    assert_eq!(second, Stored::UpToDate { elsewhere: None });
}

#[test]
fn same_as_newest_needs_the_same_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let theirs = [in_bottle(tmp.path(), "Foo", "Generic-Game")];
    let Stored::New(newest) = stored(&mut there, tmp.path(), "there", &theirs, Some(&mapper()))
    else {
        panic!("the first backup is written");
    };

    let same = stored(&mut here, tmp.path(), "here", &theirs, Some(&mapper()));
    let elsewhere = Some(newest);
    assert_eq!(same, Stored::UpToDate { elsewhere });
    let mine = [in_bottle(tmp.path(), "Foo", "Other")];
    let other = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert!(matches!(other, Stored::New(_)), "{other:?}");
}

#[test]
fn unreadable_keeps_the_staged_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let stage_dir = tmp.path().join("stage");
    let mut scan = in_bottle(tmp.path(), "Foo", "Generic-Game");
    let prefix = scan.prefix_origin.clone();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();

    // The prefix could not be read, so the scan found the game in none.
    scan.prefix_origin = None;
    scan.unreadable = vec![tmp.path().join("pfx")];
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(staged_meta(&stage_dir).prefix, prefix);

    scan.unreadable.clear();
    stage(&scan, &RegistryExport::default(), &stage_dir).unwrap();
    assert_eq!(staged_meta(&stage_dir).prefix, None);
}

#[test]
fn staged_meta_holds_no_home_path_or_user() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("zorglub");
    let prefix = home.join("Games/wine-pfx");
    let user_home = prefix.join("drive_c/users/zorglub");
    write(&prefix.join("user.reg"), "WINE REGISTRY Version 2\n");
    write(&user_home.join("AppData/Roaming/Foo/save.dat"), "foo");
    let manifest = parse_yaml("Foo:\n  files:\n    <winAppData>/Foo: {}\n").unwrap();
    let mut config = AppConfig::new("/repo".into(), PasswordMode::None);
    config.roots = vec![Root {
        path: prefix.clone(),
        kind: RootKind::WinePrefix,
    }];
    let folders = LinuxFolders::new(
        "zorglub".into(),
        home.clone(),
        home.join(".local/share"),
        home.join(".config"),
    );
    let env = Environment {
        native: Some(Context::Linux(folders)),
        ..Environment::default()
    };
    let report = scan(&manifest, &config, &env, |_, _| {});
    assert_eq!(report.problems, []);

    let stage_dir = tmp.path().join("stage");
    stage(&report.games[0], &RegistryExport::default(), &stage_dir).unwrap();
    let text = fs::read_to_string(stage_dir.join(META_FILE)).unwrap();
    assert!(text.contains("<home>/Games/wine-pfx"), "{text}");
    assert!(!text.contains("zorglub"), "{text}");
    let tmp_path = tmp.path().to_str().unwrap();
    assert!(!text.contains(tmp_path), "{text}");
}

#[test]
fn other_registry_values_with_the_same_files_are_not_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
    user_reg(&first, "first");
    user_reg(&second, "second");
    let mut mine = game_with_save(tmp.path(), "Foo", "foo");
    mine.registry_keys = vec![format!("{HKCU}\\Software\\Foo")];
    let mut theirs = mine.clone();
    mine.registry_source = Some(RegistrySource::WinePrefix(first));
    theirs.registry_source = Some(RegistrySource::WinePrefix(second));
    stored(&mut there, tmp.path(), "there", &[theirs], Some(&mapper()));

    let outcome = stored(&mut here, tmp.path(), "here", &[mine], Some(&mapper()));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

/// Backs up `theirs` from the host `there`, staged below `root/there`, as the newest backup; it
/// asks, since `there` has no base, so it is backed up anyway.
fn newer_from_there(there: &mut Storage, root: &Path, theirs: &[GameScan]) -> SnapshotInfo {
    let slug = slug(&theirs[0].title);
    let stage_root = root.join("there");
    let outcomes = backup_by_state(there, theirs, &stage_root, &mapper(), &[&slug]);
    let Ok(Stored::New(newer)) = &outcomes[0].result else {
        panic!("{outcomes:?}");
    };
    newer.clone()
}

#[test]
fn behind_makes_no_snapshot_even_once_the_base_is_forgotten() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    let Stored::New(base) = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper())) else {
        panic!("the first backup is written");
    };
    let newer = newer_from_there(&mut there, tmp.path(), &theirs);
    here.forget(&[&base.id]).unwrap();

    let outcomes = backup_by_state(&mut here, &mine, &tmp.path().join("here"), &mapper(), &[]);
    let behind = Stored::Behind { newest: newer };
    assert_eq!(outcomes[0].result.as_ref().unwrap(), &behind);
    assert_eq!(outcomes[0].base, None);
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 1);
}

#[test]
fn behind_is_backed_up_as_the_newest_when_the_user_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    let newer = newer_from_there(&mut there, tmp.path(), &theirs);
    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert_eq!(outcome, Stored::Behind { newest: newer });

    let stage_root = tmp.path().join("here");
    let slug = slug("Foo");
    let outcomes = backup_by_state(&mut here, &mine, &stage_root, &mapper(), &[&slug]);
    let Ok(Stored::New(snapshot)) = &outcomes[0].result else {
        panic!("{outcomes:?}");
    };
    let staged = hash_list(&stage_root.join(&slug));
    let base = sync::Base::new(snapshot.id.clone(), Some(staged));
    assert_eq!(outcomes[0].base, Some(base));
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 3);

    // The newest now, so the next backup is up to date rather than behind.
    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert!(matches!(outcome, Stored::UpToDate { .. }), "{outcome:?}");
}

#[test]
fn changed_on_both_is_backed_up_only_when_the_user_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    let newer = newer_from_there(&mut there, tmp.path(), &theirs);
    write(&mine[0].files[0].real, "baz");

    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert_eq!(outcome, Stored::ChangedOnBoth { newest: newer });
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 2);

    let stage_root = tmp.path().join("here");
    let slug = slug("Foo");
    let outcomes = backup_by_state(&mut here, &mine, &stage_root, &mapper(), &[&slug]);
    let Ok(Stored::New(snapshot)) = &outcomes[0].result else {
        panic!("{outcomes:?}");
    };
    let staged = hash_list(&stage_root.join(&slug));
    let base = sync::Base::new(snapshot.id.clone(), Some(staged));
    assert_eq!(outcomes[0].base, Some(base));
}

/// What `backup_games` did for the single game in `games`, staged below `stage_root`, with no
/// base recorded, as on a PC upgraded from 0.10.0, and the slugs `back_up_anyway`.
fn without_records(
    storage: &mut Storage,
    games: &[GameScan],
    stage_root: &Path,
    back_up_anyway: &[&str],
) -> GameBackup {
    let (mapper, bases) = (mapper(), Bases::default());
    let back_up_anyway = back_up_anyway.iter().map(|&slug| slug.to_owned()).collect();
    let by_state = ByState {
        mapper: &mapper,
        bases: &bases,
        scope: "repo",
        back_up_anyway: &back_up_anyway,
    };
    let mut outcomes =
        backup_games(storage, games, stage_root, &[], Some(&by_state), |_| {}).unwrap();
    outcomes.remove(0)
}

#[test]
fn the_reported_case_is_behind_through_the_seed() {
    // A backed up A1; JOAN-XPS-9730 backed up other saves, now the newest; A did not change.
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "JOAN-XPS-9730");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    let stage_root = tmp.path().join("here");
    let first = without_records(&mut here, &mine, &stage_root, &[]);
    assert!(matches!(first.result, Ok(Stored::New(_))), "{first:?}");
    let slug = slug("Foo");
    let newer = without_records(&mut there, &theirs, &tmp.path().join("there"), &[&slug]);
    let Ok(Stored::New(newer)) = newer.result else {
        panic!("{newer:?}");
    };

    let outcome = without_records(&mut here, &mine, &stage_root, &[]);
    assert_eq!(outcome.result.unwrap(), Stored::Behind { newest: newer });
    assert_eq!(outcome.base, None);
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 2);
}

#[test]
fn an_upgraded_pc_asks_about_a_game_it_changed_since_its_own_newest_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    let stage_root = tmp.path().join("stage");
    // As 0.10.0 made it: no base recorded.
    let first = without_records(&mut storage, &games, &stage_root, &[]);
    let Ok(Stored::New(newest)) = first.result else {
        panic!("{first:?}");
    };
    write(&games[0].files[0].real, "changed");

    let outcome = without_records(&mut storage, &games, &stage_root, &[]);
    assert_eq!(outcome.result.unwrap(), Stored::UnknownBase { newest });
    assert_eq!(outcome.base, None);
    assert_eq!(storage.snapshots("salvajocs").unwrap().len(), 1);
}

#[test]
fn ahead_is_backed_up_even_when_the_staged_tree_is_this_hosts_last_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    let newer = newer_from_there(&mut there, tmp.path(), &theirs);
    // This PC restored the newer saves, then a launcher's cloud sync put its own back.
    let restored = sync::Base::new(newer.id, None);
    let bases = tmp.path().join("here.bases");
    sync::record(&bases, "repo", [(slug("Foo"), restored)]).unwrap();

    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert!(matches!(outcome, Stored::New(_)), "{outcome:?}");
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 3);
}

#[test]
fn a_newer_pre_restore_snapshot_is_not_compared_with() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let mine = [game_with_save(tmp.path(), "Foo", "foo")];
    let theirs = [game_with_save(&tmp.path().join("there"), "Foo", "bar")];
    assert!(matches!(
        stored(&mut here, tmp.path(), "here", &mine, Some(&mapper())),
        Stored::New(_)
    ));
    let stage = tmp.path().join("there");
    let safety = [crate::restore::PRE_RESTORE_TAG];
    backup_games(&mut there, &theirs, &stage, &safety, None, |_| {}).unwrap();

    // Equal to the pre-restore snapshot, not to the newest regular one.
    write(&mine[0].files[0].real, "bar");
    let outcome = stored(&mut here, tmp.path(), "here", &mine, Some(&mapper()));
    assert!(matches!(outcome, Stored::New(_)), "{outcome:?}");
}

#[test]
fn a_game_equal_to_this_hosts_newest_is_unchanged_whatever_its_mtimes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games = [game_with_save(tmp.path(), "Foo", "foo")];
    assert!(matches!(
        stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper())),
        Stored::New(_)
    ));
    // rustic alone would store the new mtime as a new snapshot.
    touch(&games[0].files[0].real, 1_000_000);

    let outcome = stored(&mut storage, tmp.path(), "stage", &games, Some(&mapper()));
    assert_eq!(outcome, Stored::UpToDate { elsewhere: None });
    assert_eq!(storage.snapshots("salvajocs").unwrap().len(), 1);
}

/// A native Linux user at `root/home` whose custom game `Foo` pairs `<home>/g` with
/// `<winAppData>/G`, with an empty manifest.
fn linux_build(root: &Path) -> (Manifest, AppConfig, Environment) {
    let home = root.join("home");
    let mut game = CustomGame::new("Foo".into(), GameEntry::default(), Integration::Extend);
    game.pairs = vec![Pair {
        linux: "<home>/g".into(),
        windows: "<winAppData>/G".into(),
    }];
    let mut config = AppConfig::new("/repo".into(), PasswordMode::None);
    config.custom_games = vec![game];
    let folders = LinuxFolders::new(
        "me".into(),
        home.clone(),
        home.join(".local/share"),
        home.join(".config"),
    );
    let env = Environment {
        native: Some(Context::Linux(folders)),
        ..Environment::default()
    };
    (Manifest::default(), config, env)
}

/// `Foo` with the save `contents` found on the Linux build below `root/home`, and on the
/// Windows build below `root/win`.
fn both_builds(root: &Path, contents: &str) -> (GameScan, GameScan) {
    let mine = write(&root.join("home/g/save.sav"), contents);
    let mut linux = game("Foo", vec![found(Base::Home, "g/save.sav", &mine)]);
    linux.roots = vec![(Base::Home, "g".into())];
    let theirs = write(&root.join("win/G/save.sav"), contents);
    let mut windows = game("Foo", vec![found(Base::WinAppData, "G/save.sav", &theirs)]);
    windows.roots = vec![(Base::WinAppData, "G".into())];
    (linux, windows)
}

#[test]
fn a_game_equal_to_the_other_builds_newest_makes_no_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (linux, windows) = both_builds(tmp.path(), "foo");
    let Stored::New(theirs) = stored(&mut there, tmp.path(), "there", &[windows], None) else {
        panic!("the first backup is written");
    };
    let (manifest, config, env) = linux_build(tmp.path());
    let mapper = Mapper::new(&manifest, &config, &env);

    let outcome = stored(&mut here, tmp.path(), "here", &[linux], Some(&mapper));
    let elsewhere = Some(theirs);
    assert_eq!(outcome, Stored::UpToDate { elsewhere });
    assert_eq!(here.snapshots("salvajocs").unwrap().len(), 1);
}

#[test]
fn the_safety_backup_never_maps() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (linux, windows) = both_builds(tmp.path(), "foo");
    stored(&mut there, tmp.path(), "there", &[windows], None);
    let (manifest, config, env) = linux_build(tmp.path());
    let mapper = Mapper::new(&manifest, &config, &env);
    let games = [linux];
    let outcome = stored(&mut here, tmp.path(), "here", &games, Some(&mapper));
    assert!(matches!(outcome, Stored::UpToDate { .. }), "{outcome:?}");

    let outcome = stored(&mut here, tmp.path(), "here", &games, None);
    assert!(matches!(outcome, Stored::New(_)), "{outcome:?}");
}

#[test]
fn a_game_with_a_folder_of_the_other_build_without_a_place_is_not_up_to_date() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (linux, mut windows) = both_builds(tmp.path(), "foo");
    let other = write(&tmp.path().join("win/H/x"), "x");
    windows.files.push(found(Base::WinDocuments, "H/x", &other));
    windows.roots.push((Base::WinDocuments, "H".into()));
    stored(&mut there, tmp.path(), "there", &[windows], None);
    let (manifest, config, env) = linux_build(tmp.path());
    let mapper = Mapper::new(&manifest, &config, &env);

    let outcome = stored(&mut here, tmp.path(), "here", &[linux], Some(&mapper));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

#[test]
fn a_game_with_registry_keys_on_one_build_only_is_not_up_to_date() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (linux, mut windows) = both_builds(tmp.path(), "foo");
    let prefix = tmp.path().join("pfx");
    user_reg(&prefix, "value");
    windows.registry_keys = vec![format!("{HKCU}\\Software\\Foo")];
    windows.registry_source = Some(RegistrySource::WinePrefix(prefix));
    stored(&mut there, tmp.path(), "there", &[windows], None);
    let (manifest, config, env) = linux_build(tmp.path());
    let mapper = Mapper::new(&manifest, &config, &env);

    let outcome = stored(&mut here, tmp.path(), "here", &[linux], Some(&mapper));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

#[test]
fn a_stale_hash_list_of_the_other_build_is_never_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let mut here = init_repo(tmp.path());
    let mut there = open_as(tmp.path(), "there");
    let (linux, windows) = both_builds(tmp.path(), "foo");
    let theirs = tmp.path().join("theirs");
    stage(&windows, &RegistryExport::default(), &theirs).unwrap();
    // As 0.5.0 restages a changed save of the same size: the list still describes "foo".
    let staged = theirs.join("files/WinAppData/G/save.sav");
    fs::write(&staged, "bar").unwrap();
    touch(&staged, 2_000_000);
    store_staged(&mut there, &theirs, "Foo");
    let (manifest, config, env) = linux_build(tmp.path());
    let mapper = Mapper::new(&manifest, &config, &env);

    let outcome = stored(&mut here, tmp.path(), "here", &[linux], Some(&mapper));
    assert!(matches!(outcome, Stored::UnknownBase { .. }), "{outcome:?}");
}

/// Hashes a 64 MiB file (ADR-0018):
/// `cargo test --release -p salvajocs-core time_hashing -- --ignored --nocapture`.
#[test]
#[ignore = "timing"]
fn time_hashing_64_mib() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("big.sav");
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let bytes: Vec<u8> = (0..64 * 1024 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    fs::write(&path, bytes).unwrap();
    let started = std::time::Instant::now();
    sha256_file(&path).unwrap();
    println!("64 MiB hashed in {:?}", started.elapsed());
}

/// One reindex plus 20 per-game backups on a local repo, first new, then unchanged, then from
/// another host with the same saves (ADR-0010, ADR-0018): `cargo test --release -p salvajocs-core time_twenty_game_backup -- --ignored
/// --nocapture`.
#[test]
#[ignore = "timing"]
fn time_twenty_game_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let games: Vec<GameScan> = (0..20)
        .map(|i| {
            game_with_save(
                tmp.path(),
                &format!("Game {i}"),
                &i.to_string().repeat(100_000),
            )
        })
        .collect();
    let stage_root = tmp.path().join("stage");
    for run in ["new", "unchanged"] {
        let started = std::time::Instant::now();
        let outcomes = backup_by_state(&mut storage, &games, &stage_root, &mapper(), &[]);
        let count = written(&outcomes).iter().flatten().count();
        println!("{run}: {count} snapshots in {:?}", started.elapsed());
    }
    // Another host with the same saves but other mtimes: every file is hashed and compared.
    let mut there = open_as(tmp.path(), "there");
    for game in &games {
        touch(&game.files[0].real, 1_000_000);
    }
    let started = std::time::Instant::now();
    let stage_root = tmp.path().join("there");
    let outcomes = backup_by_state(&mut there, &games, &stage_root, &mapper(), &[]);
    let count = written(&outcomes).iter().flatten().count();
    println!(
        "same as newest elsewhere: {count} snapshots in {:?}",
        started.elapsed()
    );
}

/// Path rules unticking a folder and ticking a file again below it.
fn rules() -> BTreeMap<String, bool> {
    BTreeMap::from([
        ("WinAppData/Game/old".to_owned(), false),
        ("WinAppData/Game/old/keep.sav".to_owned(), true),
    ])
}

#[test]
fn stage_records_the_selection_in_hashes() {
    let tmp = tempfile::tempdir().unwrap();
    let plain = game_with_save(tmp.path(), "Foo", "foo");
    let unticked = GameScan {
        selection: rules(),
        ..plain.clone()
    };
    let (with, without) = (tmp.path().join("with"), tmp.path().join("without"));

    let listed = stage(&unticked, &RegistryExport::default(), &with).unwrap();
    assert_eq!(listed.selection, rules());
    assert_eq!(hash_list(&with), listed);
    // Neither the meta hash nor the content comparison sees the rules.
    let other = stage(&plain, &RegistryExport::default(), &without).unwrap();
    assert!(other.selection.is_empty());
    assert_eq!(listed.meta, other.meta);
    assert!(listed.same_content(&other));
    assert_eq!(meta_sha256(&unticked), meta_sha256(&plain));
}

#[test]
fn a_selection_only_change_backs_up_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut storage = init_repo(tmp.path());
    let plain = game_with_save(tmp.path(), "Foo", "foo");
    let stage_root = tmp.path().join("stage");
    let outcomes = backup_by_state(
        &mut storage,
        std::slice::from_ref(&plain),
        &stage_root,
        &mapper(),
        &[],
    );
    assert!(written(&outcomes)[0].is_some());

    let unticked = GameScan {
        selection: rules(),
        ..plain
    };
    let outcomes = backup_by_state(&mut storage, &[unticked], &stage_root, &mapper(), &[]);
    let outcome = outcomes[0].result.as_ref().unwrap();
    assert!(matches!(outcome, Stored::UpToDate { .. }), "{outcome:?}");
    assert_eq!(storage.snapshots("salvajocs").unwrap().len(), 1);
    // The staged list holds the new rules for the next snapshot.
    assert_eq!(hash_list(&stage_root.join(slug("Foo"))).selection, rules());
}
