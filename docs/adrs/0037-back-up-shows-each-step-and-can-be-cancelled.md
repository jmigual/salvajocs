# ADR-0037: Back up shows each step and can be cancelled

**Status:** Proposed
**Date:** 2026-12-16
**Amends:** ADR-0010 (progress of a backup run)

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
- **Cancel backup** makes every later request fail. rustic cannot interrupt a request, so reads and
  pack uploads run on a thread that a cancel leaves behind. Other writes, such as a snapshot, are
  waited for, so the run always knows which games are stored.
- A cancelled run keeps the games already stored and records their bases. It writes no snapshot of
  another game and skips the cleanup. Once the cleanup starts, it cannot be cancelled.

## Alternatives considered

- **Only name the step, without a cancel:** shows the hang but leaves closing the app as the way out.
- **A shorter default `timeout`:** it limits a whole request, so it would also fail slow uploads
  that work. The user can set it per repository.
- **Check for a cancel only between games:** a hung upload is inside a game, so the cancel would
  wait up to an hour.
- **Count the bytes sent:** rustic hands a whole pack to the HTTP client, which reports nothing
  until the server answers.

## Consequences

- A pack left behind can still reach the repository. No index names it, and a later prune removes
  it, as after a crash.
- Each request of a backup run takes a thread while it runs.
- The bytes shown are those read from the staged files, which the upload trails. Once all are read,
  the line shows what is still uploading.
