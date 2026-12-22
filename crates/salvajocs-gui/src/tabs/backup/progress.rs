//! How far the running backup is, and the lines that say so (ADR-0037).

use std::time::Duration;

use salvajocs_core::storage::{Activity, CleanupStep, CleanupTask, Monitor};
use salvajocs_core::uplink::Speed;

use super::results::GameResult;
use crate::tabs::{count, format_size};

/// How long a backup may stand still before the tab says so.
const STALLED: Duration = Duration::from_secs(30);

/// How far the running backup is, shared with its job.
#[derive(Default)]
pub(super) struct Progress {
    /// The games the backup goes through, known once its scan is done.
    pub(super) total: usize,
    /// The outcome of each game finished so far.
    pub(super) done: Vec<GameResult>,
    /// Every game is done and old backups are being removed.
    pub(super) cleaning: bool,
    /// This PC's unsent custom games and rules are being saved, before anything else.
    pub(super) sending: bool,
    /// The titles of the games to go through that are not done.
    pub(super) waiting: Vec<String>,
    /// The game being worked on, once the games are known.
    pub(super) doing: Option<Doing>,
    /// Follows the job's work in the repository, and cancels it.
    pub(super) monitor: Monitor,
    /// The repository is behind a server, so the upload speed is measured.
    pub(super) remote: bool,
    /// How fast the running upload goes, once that is known.
    pub(super) speed: Option<Speed>,
}

/// What a running backup does with one game.
pub(super) enum Doing {
    /// The game is compared with its newest backup.
    Comparing {
        title: String,
        /// Its place among the `of` games compared, from 1.
        number: usize,
        of: usize,
    },
    /// The game, by its title, is written to the repository.
    Saving(String),
}

impl Progress {
    /// What the backup does now, once its games are known.
    pub(super) fn line(&self) -> String {
        let total = count(self.total, "game");
        match &self.doing {
            Some(Doing::Comparing { title, number, of }) => {
                format!("Comparing {title}, {number} of {}", count(*of, "game"))
            }
            Some(Doing::Saving(title)) => {
                let number = self.done.len() + 1;
                let amount = amount(&self.monitor.activity())
                    .map_or_else(String::new, |amount| format!(": {amount}"));
                let speed = (self.speed).map_or_else(String::new, |speed| {
                    format!(", at {}", format_speed(speed.per_second))
                });
                format!("Backing up {title}, {number} of {total}{amount}{speed}")
            }
            None => format!("Backed up {} of {total}", self.done.len()),
        }
    }

    /// What the cleanup after the games does now.
    pub(super) fn cleaning_line(&self) -> String {
        let step = self.monitor.activity().cleanup.and_then(cleanup_step);
        step.map_or_else(
            || "Removing old backups".into(),
            |step| format!("Removing old backups: {step}"),
        )
    }

    /// The share of the games done, or compared while they are compared.
    pub(super) fn share(&self) -> f32 {
        let (done, total) = match &self.doing {
            Some(Doing::Comparing { number, of, .. }) => (number - 1, *of),
            _ => (self.done.len(), self.total),
        };
        done as f32 / total.max(1) as f32
    }

    /// The line of a game that is not done: what is done with it now, or that it waits.
    pub(super) fn waiting_line(&self, title: &str) -> String {
        match &self.doing {
            Some(Doing::Comparing { title: now, .. }) if now == title => {
                format!("{title}: comparing with its newest backup")
            }
            Some(Doing::Saving(now)) if now == title => match amount(&self.monitor.activity()) {
                Some(amount) => format!("{title}: backing up, {amount}"),
                None => format!("{title}: backing up"),
            },
            _ => format!("{title}: waiting"),
        }
    }

    /// That the backup stands still, and on what, once it has for [`STALLED`]. An upload that
    /// moves is not still, although the repository confirms it only at its end.
    pub(super) fn stalled(&self) -> Option<String> {
        if self.speed.is_some_and(|speed| speed.time_left().is_some()) {
            return None;
        }
        stalled(&self.monitor.activity())
    }

    /// What to tell about the upload while it is slow and can still be cancelled.
    pub(super) fn slow(&self) -> Option<String> {
        let speed = self.speed.filter(Speed::is_slow)?;
        if self.cleaning || self.monitor.is_cancelled() {
            return None;
        }
        Some(match speed.time_left() {
            Some(left) => format!(
                "This PC sends {}. The {} it sends now needs about {} more, and more may \
                 follow.",
                format_speed(speed.per_second),
                format_size(speed.left),
                count(left.as_secs().div_ceil(60) as usize, "minute"),
            ),
            None => format!(
                "This PC sends almost nothing, with {} still to send.",
                format_size(speed.left)
            ),
        })
    }
}

/// How far a step of the cleanup is; `None` until its size is known.
fn cleanup_step(step: CleanupStep) -> Option<String> {
    let CleanupStep { done, total, .. } = step;
    if total == 0 {
        return None;
    }
    let of = |things| format!("{done} of {}", count(total as usize, things));
    Some(match step.task {
        CleanupTask::Forget => format!("removed {}", of("backup")),
        CleanupTask::FindUsed => format!("checked {}", of("kept backup")),
        CleanupTask::List => format!("checked {}", of("folder")),
        CleanupTask::Repack => {
            format!("repacked {} of {}", format_size(done), format_size(total))
        }
        CleanupTask::Delete => format!("deleted {}", of("file")),
        _ => return None,
    })
}

/// How much of the game being saved is done; `None` until its size is known.
fn amount(activity: &Activity) -> Option<String> {
    if activity.total == 0 {
        return None;
    }
    // Everything is read before the last upload ends, so the bytes read would look finished.
    // The uploads are added up, as a small one often follows a large one.
    let sent = activity.uploaded + activity.uploading;
    if activity.read >= activity.total && sent > 0 {
        let sent = format_size(sent);
        return Some(match activity.uploaded {
            0 => format!("uploading {sent}"),
            uploaded => format!("uploaded {} of {sent}", format_size(uploaded)),
        });
    }
    let (read, total) = (format_size(activity.read), format_size(activity.total));
    Some(format!("{read} of {total}"))
}

/// A speed in Mbit/s, as internet providers give it.
fn format_speed(per_second: u64) -> String {
    let mbits = per_second as f64 * 8.0 / 1e6;
    if mbits < 0.1 {
        "less than 0.1 Mbit/s".into()
    } else {
        format!("{mbits:.1} Mbit/s")
    }
}

fn stalled(activity: &Activity) -> Option<String> {
    if activity.idle < STALLED {
        return None;
    }
    let seconds = activity.idle.as_secs();
    let time = match seconds / 60 {
        0 => format!("{seconds} s"),
        minutes => format!("{minutes} min"),
    };
    Some(if activity.uploading > 0 {
        let size = format_size(activity.uploading);
        format!("No progress for {time}: the repository has not confirmed an upload of {size}")
    } else {
        format!("No progress for {time}")
    })
}

#[cfg(test)]
mod tests;
