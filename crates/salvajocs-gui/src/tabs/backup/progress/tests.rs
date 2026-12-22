use super::*;

const MIB: u64 = 1024 * 1024;

#[test]
fn the_line_names_the_game_and_its_place() {
    let mut progress = Progress {
        total: 3,
        ..Progress::default()
    };
    assert_eq!(progress.line(), "Backed up 0 of 3 games");
    progress.doing = Some(Doing::Comparing {
        title: "Foo".into(),
        number: 2,
        of: 4,
    });
    assert_eq!(progress.line(), "Comparing Foo, 2 of 4 games");
    progress.doing = Some(Doing::Saving("Foo".into()));
    assert_eq!(progress.line(), "Backing up Foo, 1 of 3 games");
}

#[test]
fn each_waiting_game_says_what_is_done_with_it() {
    let mut progress = Progress {
        doing: Some(Doing::Comparing {
            title: "Foo".into(),
            number: 1,
            of: 2,
        }),
        ..Progress::default()
    };
    assert_eq!(
        progress.waiting_line("Foo"),
        "Foo: comparing with its newest backup"
    );
    assert_eq!(progress.waiting_line("Bar"), "Bar: waiting");
    progress.doing = Some(Doing::Saving("Bar".into()));
    assert_eq!(progress.waiting_line("Foo"), "Foo: waiting");
    assert_eq!(progress.waiting_line("Bar"), "Bar: backing up");
}

#[test]
fn the_amount_turns_to_the_upload_once_everything_is_read() {
    let amount = |read, total, uploading, uploaded| {
        let mut activity = Activity::new(read * MIB, total * MIB, uploading * MIB, Duration::ZERO);
        activity.uploaded = uploaded * MIB;
        amount(&activity)
    };
    let is = |amount: Option<String>, line| assert_eq!(amount.as_deref(), Some(line));
    assert_eq!(amount(0, 0, 0, 0), None);
    is(amount(12, 40, 8, 2), "12.0 MiB of 40.0 MiB");
    is(amount(40, 40, 0, 0), "40.0 MiB of 40.0 MiB");
    is(amount(40, 40, 32, 0), "uploading 32.0 MiB");
    is(amount(40, 40, 2, 32), "uploaded 32.0 MiB of 34.0 MiB");
    // Between two uploads.
    is(amount(40, 40, 0, 34), "uploaded 34.0 MiB of 34.0 MiB");
}

#[test]
fn a_backup_that_stands_still_says_so_after_half_a_minute() {
    let stalled = |seconds, uploading| {
        stalled(&Activity::new(
            0,
            0,
            uploading,
            Duration::from_secs(seconds),
        ))
    };
    assert_eq!(stalled(29, MIB), None);
    assert_eq!(stalled(30, 0).as_deref(), Some("No progress for 30 s"));
    assert_eq!(
        stalled(150, 32 * MIB).as_deref(),
        Some("No progress for 2 min: the repository has not confirmed an upload of 32.0 MiB")
    );
}

#[test]
fn each_step_of_the_cleanup_says_how_far_it_is() {
    let line = |task, done, total| cleanup_step(CleanupStep::new(task, done, total));
    for (task, expected) in [
        (CleanupTask::Forget, "removed 3 of 12 backups"),
        (CleanupTask::FindUsed, "checked 3 of 12 kept backups"),
        (CleanupTask::List, "checked 3 of 12 folders"),
        (CleanupTask::Delete, "deleted 3 of 12 files"),
    ] {
        assert_eq!(line(task, 3, 12).as_deref(), Some(expected));
        assert_eq!(line(task, 0, 0), None, "{task:?} of unknown size");
    }
    assert_eq!(
        line(CleanupTask::Repack, 3 * MIB, 12 * MIB).as_deref(),
        Some("repacked 3.0 MiB of 12.0 MiB")
    );
    assert_eq!(Progress::default().cleaning_line(), "Removing old backups");
}

fn uploading_at(per_second: u64, left: u64) -> Progress {
    Progress {
        total: 1,
        doing: Some(Doing::Saving("Foo".into())),
        speed: Some(Speed::new(per_second, left)),
        ..Progress::default()
    }
}

#[test]
fn a_slow_upload_is_told_with_its_speed_and_the_time_left() {
    let progress = uploading_at(50_000, 30 * MIB);
    assert_eq!(
        progress.line(),
        "Backing up Foo, 1 of 1 game, at 0.4 Mbit/s"
    );
    assert_eq!(
        progress.slow().unwrap(),
        "This PC sends 0.4 Mbit/s. The 30.0 MiB it sends now needs about 11 minutes more, \
         and more may follow."
    );
    assert_eq!(
        uploading_at(0, 30 * MIB).slow().unwrap(),
        "This PC sends almost nothing, with 30.0 MiB still to send."
    );
    assert_eq!(uploading_at(1_000_000, 30 * MIB).slow(), None);
}

#[test]
fn nothing_is_asked_about_a_backup_that_cannot_or_will_stop() {
    let mut progress = uploading_at(50_000, 30 * MIB);
    progress.cleaning = true;
    assert_eq!(progress.slow(), None);
    progress.cleaning = false;
    progress.monitor.cancel();
    assert_eq!(progress.slow(), None);
}
