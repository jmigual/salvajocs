//! Running a restore of one game: what it deletes, the base it records for this PC, and its result
//! (ADR-0005, ADR-0035, ADR-0036).

use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, anyhow};
use eframe::egui::{self, Ui};
use salvajocs_core::backup;
use salvajocs_core::changes;
use salvajocs_core::config::AppConfig;
use salvajocs_core::layout::Hashes;
use salvajocs_core::manifest::Manifest;
use salvajocs_core::restore::{self, RestorePlan, RestoreReport, RunError, SafetyBackup, Write};
use salvajocs_core::scan::Environment;
use salvajocs_core::selection::{GameSettings, Pending};
use salvajocs_core::slug::slug;
use salvajocs_core::storage::{SnapshotInfo, Storage, StorageError};
use salvajocs_core::sync::{self, Base};

use super::RestoreTab;
use super::batch::remove_stale_restore_dirs;
use super::dirs::{own_dir, remove_dir};
use super::plan::{Fetched, delete_key, deletes_on, target_key, ticked_plan};
use crate::job::Job;
use crate::state::{State, lock_storage};
use crate::tabs::backup::choices::{self, Games, Saved};
use crate::tabs::backup::run::to_stage;
use crate::tabs::count;
use crate::tabs::tree::{Clicked, FileTree, Mode, Row, Slot};
use crate::theme::{self, icons};

/// What a finished restore shows.
pub(super) struct Restored {
    pub(super) title: String,
    pub(super) safety_backup: String,
    /// One line per failed write or deletion, for the registry and per file kept after all, with
    /// whether it failed, and one when the base could not be updated or was updated without this
    /// PC's saves.
    pub(super) lines: Vec<(String, bool)>,
    /// How many files were written, and how many deleted.
    pub(super) written: usize,
    pub(super) deleted: usize,
    /// The written and the deleted files, by where they are on this PC.
    pub(super) files: FileTree,
    /// The path of each row `files` was built from.
    pub(super) paths: Vec<PathBuf>,
}

impl Restored {
    /// What `run` did for the game `title` with `plan`. Checks which folders exist, so it runs
    /// in a job.
    pub(super) fn new(title: String, plan: &RestorePlan, report: RestoreReport) -> Self {
        let safety_backup = match report.safety_backup {
            SafetyBackup::Created(snapshot) => format!(
                "Safety backup: snapshot {} created, labelled pre-restore",
                snapshot.id.get(..8).unwrap_or(&snapshot.id)
            ),
            SafetyBackup::Unchanged => {
                "Safety backup: the repository already holds the replaced files".to_owned()
            }
            SafetyBackup::NothingExisted => {
                "Safety backup: none needed, nothing existed at the targets".to_owned()
            }
            _ => "Safety backup: unknown result".to_owned(),
        };
        let writes = (plan.writes.iter().zip(report.files)).map(|(write, result)| {
            let key = target_key(write).unwrap_or_else(|| write.target.display().to_string());
            (key, &write.target, false, result)
        });
        let deletes = (plan.deletes.iter().zip(report.deletes))
            .map(|(delete, result)| (delete_key(delete), &delete.target, true, result));
        let (mut lines, mut rows, mut paths) = (Vec::new(), Vec::new(), Vec::new());
        for (key, target, removed, result) in writes.chain(deletes) {
            if let Err(err) = result {
                let line = format!("{}: failed: {:#}", target.display(), anyhow!(err));
                lines.push((line, true));
                continue;
            }
            rows.push(Row {
                key,
                // Not shown.
                size: 0,
                real: (!removed).then(|| target.clone()),
                removed,
            });
            paths.push(target.clone());
        }
        lines.extend(report.registry.map(|result| match result {
            Ok(()) => ("Registry: restored".to_owned(), false),
            Err(err) => (format!("Registry: failed: {:#}", anyhow!(err)), true),
        }));
        let deleted = rows.iter().filter(|row| row.removed).count();
        Self {
            title,
            safety_backup,
            lines,
            written: rows.len() - deleted,
            deleted,
            files: FileTree::new(rows).existing_folders_only(),
            paths,
        }
    }

    /// Draws the safety backup line, each of `lines`, and the files as a tree under their
    /// counts. Returns the folder the user asked to open.
    pub(super) fn ui(&mut self, ui: &mut Ui) -> Option<PathBuf> {
        ui.label(&self.safety_backup);
        let (accent, error_color) = (theme::palette(ui).accent, ui.visuals().error_fg_color);
        for (line, failed) in &self.lines {
            if *failed {
                theme::status(ui, icons::X_CIRCLE, error_color, line);
            } else {
                theme::icon_label(ui, icons::CHECK_CIRCLE, accent, line);
            }
        }
        for (files, done) in [(self.written, "restored"), (self.deleted, "deleted")] {
            if files > 0 {
                let text = format!("{} {done}", count(files, "file"));
                theme::icon_label(ui, icons::CHECK_CIRCLE, accent, text);
            }
        }
        if self.paths.is_empty() {
            return None;
        }
        let (files, paths) = (&mut self.files, &self.paths);
        let clicked = theme::group(ui, |ui| {
            // Rows without controls, so they sit closer than those of the plan.
            ui.spacing_mut().interact_size.y = 24.0;
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.push_id(("restored", &self.title), |ui| {
                files.ui_with_rows(
                    ui,
                    Mode::Show,
                    &|_, _| None,
                    &|_, _, _| "Deleted from this PC".to_owned(),
                    &mut |_, index, _, slot| {
                        if let Slot::End(shown) = slot {
                            (shown.clone()).on_hover_text(paths[index].display().to_string());
                        }
                    },
                )
            })
            .inner
        });
        match clicked {
            Some(Clicked::Open(path)) => Some(path),
            Some(Clicked::Toggle(..)) | None => None,
        }
    }
}

/// What a restore job needs to update this PC's base of the game it restored (ADR-0035): the
/// restored backup, with this PC's saves after it as Back up stages them. It also checks the
/// deletions again against what to back up as it is now (ADR-0036).
pub(super) struct BaseUpdate {
    manifest: Arc<Manifest>,
    config: AppConfig,
    environment: Option<Environment>,
    config_dir: PathBuf,
    /// Back up's staging mirror, so the list is the one a Back up would stage.
    stage_root: PathBuf,
    /// What Back up would filter by, read by the first game that needs it and kept for the job:
    /// a later game's list is at worst stale, which shows it changed.
    choices: OnceCell<Result<(Pending, Games), String>>,
}

impl BaseUpdate {
    /// The update for the repository of `config`, with `state`'s manifest, environment and dirs.
    pub(super) fn new(state: &State, config: &AppConfig) -> Self {
        Self {
            manifest: state.manifest_or_empty(),
            config: config.clone(),
            environment: state.env.environment.clone(),
            config_dir: state.env.config_dir.clone(),
            stage_root: state.env.cache_dir.join("stage"),
            choices: OnceCell::new(),
        }
    }

    /// Keeps only the deletions of `plan`, made from `fetched`, that `restore::deletions` still
    /// offers with the game's selection read now, for each game afresh, so a file unticked in
    /// what to back up since the plan is kept (ADR-0036). Returns a result line for each file it
    /// keeps; when the selection cannot be read, it deletes nothing and returns one failed line
    /// instead, which also keeps [`Self::apply`] from recording the base. Call it under the
    /// storage lock taken for the restore.
    pub(super) fn recheck_deletes(
        &self,
        storage: &mut Storage,
        fetched: &Fetched,
        plan: &mut RestorePlan,
    ) -> Vec<(String, bool)> {
        if plan.deletes.is_empty() {
            return Vec::new();
        }
        let read = selections(storage, &self.config_dir, &self.config.secret_scope());
        let Some(today) = selection_of(&read, &fetched.title) else {
            plan.deletes.clear();
            let line = "No file was deleted: what to back up of this game cannot be read, so this \
                        PC's sync state was not updated.";
            return vec![(line.to_owned(), true)];
        };
        let (listed, vars, info) = (&fetched.listed, &fetched.vars, &fetched.info);
        let offered: HashSet<PathBuf> =
            (restore::deletions(listed, plan, vars, info, Some(&today)))
                .files
                .into_iter()
                .map(|delete| delete.target)
                .collect();
        let mut kept = Vec::new();
        plan.deletes.retain(|delete| {
            let offered = offered.contains(&delete.target);
            if !offered {
                let target = delete.target.display();
                let line = format!("{target}: kept: unticked in what to back up since the plan");
                kept.push((line, false));
            }
            offered
        });
        kept
    }

    /// Makes `snapshot`, which `restored` wrote (a pre-restore safety backup too), this PC's
    /// base of its game when no line of `restored` failed: no write, deletion or check of the
    /// deletions ([`Self::recheck_deletes`]). Its saves are this PC's now, as Back up stages
    /// them; none when the scan does not find the game or its settings skip it, nor when they
    /// cannot be listed, which adds a line. A failed record adds a line and leaves the restore
    /// as it is. A `plan` with an overridden write can keep the base instead
    /// ([`keeps_base`]), which adds a line. Call it while holding the repository's storage lock, taken for the restore, so
    /// no save made since is listed.
    pub(super) fn apply(
        &self,
        storage: &mut Storage,
        restored: &mut Restored,
        plan: &RestorePlan,
        snapshot: &SnapshotInfo,
    ) {
        let slug = (snapshot.tags.iter()).find_map(|tag| tag.strip_prefix("game:"));
        let Some(slug) = slug.filter(|_| restored.lines.iter().all(|(_, failed)| !failed)) else {
            return;
        };
        match keeps_base(storage, plan, snapshot, slug) {
            Ok(false) => {}
            Ok(true) => {
                let line = "Files with an overridden target were restored there, so this PC's \
                            sync state was not updated.";
                restored.lines.push((line.to_owned(), false));
                return;
            }
            Err(err) => {
                let line = format!("This PC's sync state was not updated: {:#}", anyhow!(err));
                restored.lines.push((line, true));
                return;
            }
        }
        let saves = self.saves(storage, slug).unwrap_or_else(|err| {
            let line = format!("This PC's saves were not listed in its sync state: {err:#}");
            restored.lines.push((line, true));
            None
        });
        let base = Base::new(snapshot.id.clone(), saves);
        let scope = self.config.secret_scope();
        if let Err(err) = sync::record(&self.config_dir, &scope, [(slug.to_owned(), base)]) {
            let line = format!("This PC's sync state was not updated: {:#}", anyhow!(err));
            restored.lines.push((line, true));
        }
    }

    /// Stages the game `game_slug` as Back up would now ([`to_stage`]), scanning only it, and
    /// returns its staged list; `None` when the scan does not find it or its settings skip it.
    /// Fails, without scanning, when the pending changes or the settings cannot be read: Back up
    /// would then use the choices it shows, which this job does not have.
    fn saves(&self, storage: &mut Storage, game_slug: &str) -> anyhow::Result<Option<Hashes>> {
        let choices = self
            .choices
            .get_or_init(|| read_choices(storage, &self.config_dir));
        let (pending, games) = choices.as_ref().map_err(|err| anyhow!(err.clone()))?;
        let environment = (self.environment.clone()).unwrap_or_else(Environment::detect);
        let (_, _, scanned) = to_stage(
            Ok(games.clone()),
            Some(pending),
            &Games::new(),
            (&self.manifest, &self.config, &environment),
            |title| slug(title) == game_slug,
            |_, _| {},
        );
        let Some(game) = scanned.first() else {
            return Ok(None);
        };
        Ok(Some(backup::stage_game(game, &self.stage_root)?))
    }
}

/// Whether a restore of `snapshot` of the game `slug` with `plan` leaves this PC's base as it is,
/// since an overridden file is elsewhere and the saves here may still be the old ones:
/// - of the newest backup: as the base it would let Back up store the old saves without asking;
/// - of another one when nothing was written or deleted in its own place. Otherwise the base
///   must become it: these saves are older, and with the newest as the base they would be stored
///   without asking.
fn keeps_base(
    storage: &Storage,
    plan: &RestorePlan,
    snapshot: &SnapshotInfo,
    slug: &str,
) -> Result<bool, StorageError> {
    let overridden = |write: &Write| write.target_file.is_none();
    if !plan.writes.iter().any(overridden) {
        return Ok(false);
    }
    if plan.writes.iter().all(overridden) && plan.deletes.is_empty() && plan.registry.is_none() {
        return Ok(true);
    }
    let snapshots = storage.snapshots(&format!("game:{slug}"))?;
    Ok(changes::newest(&snapshots, slug).is_some_and(|newest| newest.id == snapshot.id))
}

/// This PC's pending changes and the repository's settings, or why they cannot be read.
fn read_choices(storage: &mut Storage, config_dir: &Path) -> Result<(Pending, Games), String> {
    let pending = Pending::load(config_dir)
        .context("the pending choices of what to back up cannot be read")
        .map_err(|err| format!("{err:#}"))?;
    let games = choices::read(storage)
        .context("what to back up cannot be read")
        .map_err(|err| format!("{err:#}"))?;
    Ok((pending, games))
}

/// Each game's selection now: the repository's settings with this PC's pending changes for the
/// repository `scope` replayed, or why they cannot be read.
pub(super) fn selections(
    storage: &mut Storage,
    config_dir: &Path,
    scope: &str,
) -> Result<Games, String> {
    let (pending, games) = read_choices(storage, config_dir)?;
    Ok(choices::replay(games, Some(&pending), scope))
}

/// The selection of the game `title` among `selections`: the default for a game without
/// settings, `None` when they cannot be read.
pub(super) fn selection_of(
    selections: &Result<Games, String>,
    title: &str,
) -> Option<GameSettings> {
    match selections.as_ref().ok()?.get(title) {
        Some(Ok(settings)) => Some(settings.clone()),
        Some(Err(_)) => None,
        None => Some(GameSettings::default()),
    }
}

/// Drops `plan`'s deletions when the Backup tab could not save its latest change to what to
/// back up (`saved`), which the restore cannot read (ADR-0036); returns the failed line saying
/// so, which also keeps the base from being recorded.
pub(super) fn unsaved_deletes(plan: &mut RestorePlan, saved: Saved) -> Option<(String, bool)> {
    if saved != Saved::Failed || plan.deletes.is_empty() {
        return None;
    }
    plan.deletes.clear();
    let line = "No file was deleted: the latest change to what to back up was not saved, so this \
                PC's sync state was not updated.";
    Some((line.to_owned(), true))
}

impl RestoreTab {
    /// Downloads the planned snapshot into its cleared work dir, then runs the ticked part of the
    /// plan behind a safety backup staged in its own dir under the cache dir. A failed download
    /// writes nothing, not even the safety backup.
    pub(super) fn start_restore(&mut self, ctx: &egui::Context, state: &State) {
        let (Some(preview), Some(config)) = (&self.preview, &state.config) else {
            return;
        };
        self.error = None;
        self.restored = None;
        self.batch.clear_result();
        let on = deletes_on(state, &preview.fetched.title);
        let mut plan = ticked_plan(
            &preview.plan,
            &preview.tree.keys,
            &preview.keys,
            &preview.selection,
            &preview.deleted(on),
        );
        let unsaved = unsaved_deletes(&mut plan, self.choices_saved);
        let fetched = preview.fetched.clone();
        let stage_root = own_dir(&state.env.cache_dir, "restore-stage");
        let cache_dir = state.env.cache_dir.clone();
        let base_update = BaseUpdate::new(state, config);
        let wineserver_running = state.env.wineserver_running;
        self.restoring = Some(Job::spawn(ctx, move || {
            // Each session makes dirs of its own, and an earlier one may have left its.
            remove_stale_restore_dirs(&cache_dir);
            let staged = &fetched.listed.staged;
            remove_dir(&staged.root)
                .with_context(|| format!("cannot clear {}", staged.root.display()))?;
            let mut storage = lock_storage(&fetched.storage)?;
            restore::download(&mut storage, &fetched.listed)
                .context("the backup cannot be fetched")?;
            let title = fetched.title.clone();
            let kept = base_update.recheck_deletes(&mut storage, &fetched, &mut plan);
            let report =
                restore::run(&mut storage, &title, &plan, &stage_root, wineserver_running)?;
            let mut restored = Restored::new(title, &plan, report);
            restored.lines.extend(unsaved.into_iter().chain(kept));
            base_update.apply(&mut storage, &mut restored, &plan, &fetched.listed.snapshot);
            Ok(restored)
        }));
    }

    /// The result of the last restore of one game. Returns the folder the user asked to open.
    pub(super) fn restored_ui(&mut self, ui: &mut Ui) -> Option<PathBuf> {
        let restored = self.restored.as_mut()?;
        ui.heading(format!("Restored {}", restored.title));
        let opened = restored.ui(ui);
        ui.add_space(16.0);
        opened
    }
}

/// What a failed restore job tells the user; nothing was written.
pub(super) fn describe_run_error(err: &anyhow::Error) -> String {
    match err.downcast_ref::<RunError>() {
        Some(RunError::WineserverRunning) => "Nothing was restored: a Wine or Proton program is \
             running. Close the game and Wine first, then restore again."
            .to_owned(),
        _ => format!("Nothing was restored: {err:#}"),
    }
}
