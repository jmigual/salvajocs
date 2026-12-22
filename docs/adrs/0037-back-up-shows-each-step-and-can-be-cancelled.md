# ADR-0037: Back up shows each step and can be cancelled

**Status:** Accepted (the user's OK, 2026-12-16)
**Date:** 2026-12-16
**Amends:** ADR-0010 (progress of a backup run)
**Amended:** 2026-12-22: the cleanup shows its steps, and a WebDAV repository's data folders are
listed 8 at a time.

## Context

Back up compares every game before it stores the first (ADR-0035), and the bar counted only
finished games, so it read "Backed up 0 of N games" through most of a run. An upload that a WebDAV
server never confirmed kept that line for 10 minutes, rustic's default `timeout`, and then for each
of 5 retries. rustic only logs a retry, and the app shows no log. The only way out was to close the
app.

## Decision

- `backup_games` reports a `Step` per game: `Compare`, `Store`, `Done`.
- `storage::Monitor`, given to `Storage::watch` for the length of a run, follows the repository's
  requests and the bytes rustic reads. `Storage` wraps its backend for this, so it sees every
  request, whichever the service.
- The bar names the game and the step. "This backup" lists every game. After 30 s in which no
  request started or ended and no byte was read, the bar says so, with the size of the unconfirmed
  uploads.
- `uplink::Uplink` measures the upload speed from what the network cards of the PC count
  (`sysinfo`), for a repository behind a server. The bar shows it from 5 s into an upload. Below
  2 Mbit/s, with 10 s or more to go, a dialog asks once per run: **Keep waiting** or **Stop the
  backup**. The app never stops a slow upload itself.
- One request may take 1 hour, not rustic's 10 minutes, unless the repository's `timeout` says
  otherwise. Waiting is no choice when the upload is cut off and starts again from zero.
- **Cancel backup** makes every later request fail. rustic cannot interrupt a request, so reads and
  pack uploads run on a thread that a cancel leaves behind. Other writes, such as a snapshot, are
  waited for, so the run always knows which games are stored.
- A cancelled run keeps the games already stored and records their bases. It writes no snapshot of
  another game and skips the cleanup. Once the cleanup starts, it cannot be cancelled.
- The cleanup shows its step and how far it is (`CleanupStep`). rustic names its steps only by
  text, so `CleanupTask::of` matches those texts and a test runs a real prune to check them.
- A prune lists all packs. OpenDAL does that on WebDAV with one request per folder of `data/`, 257
  in a row, because servers such as Nextcloud refuse a listing of the whole tree. `ByFolder` lists 8
  folders at a time instead, or as many as `connections` allows if that is lower. What the prune
  keeps and deletes does not change.

## Alternatives considered

- **Only name the step, without a cancel:** shows the hang but leaves closing the app as the way out.
- **A shorter default `timeout`:** it limits a whole request, so it would also fail slow uploads
  that work.
- **Smaller packs:** less is lost when an upload fails, but the repository gets more files and the
  setting is shared by all PCs.
- **Check for a cancel only between games:** a hung upload is inside a game, so the cancel would
  wait up to an hour.
- **Count the bytes of the upload itself:** rustic hands a whole pack to the HTTP client, which
  reports nothing until the server answers. It needs an uploader of our own per service.

- **Skip the prune while the marked packs are too young to delete:** most backups would end sooner,
  but a pack another PC's backup reused after it was marked would stay unrestorable for up to 23 h
  (ADR-0015).
- **An OpenDAL operator of our own to list the folders:** it would reuse its connections, but needs
  a copy of rustic's HTTP options (certificates, timeouts), and two more dependencies.

## Consequences

- Each folder is listed through a backend of its own, so each opens a new connection.
- As before, a folder that cannot be listed after rustic's retries counts as empty. The prune then
  stops before it changes anything if a pack in use seems missing.
- A pack left behind can still reach the repository. No index names it, and a later prune removes
  it, as after a crash.
- The speed counts all the traffic of the busiest card, so another program's upload can hide a slow
  one. A server on the same PC is not seen, and its slow upload reads as "almost nothing".
- A server that keeps the connection but never answers holds a request for up to 1 hour, also in a
  restore. A dead connection ends sooner: the HTTP client checks it.
- Each request of a backup run takes a thread while it runs.
- The bytes shown are those read from the staged files, which the upload trails. Once all are read,
  the line shows the game's confirmed uploads, out of those started. rustic does not tell what
  follows, so that total can grow a little.
