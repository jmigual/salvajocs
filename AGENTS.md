# AGENTS.md

Salvajocs backs up PC game saves into a restic-compatible repository and restores them, also
between Linux and Windows. Rust workspace, egui app.

## Where things are

| You want to | Go to |
| --- | --- |
| Change scanning, storage, backup, restore, sync or the config | `crates/salvajocs-core`: all logic |
| Change a screen, a dialog, the bars or a job | `crates/salvajocs-gui`: the app, crate name `salvajocs` |
| Know why something is as it is | `docs/adrs/README.md`: read the table, open only the rows whose "Read when" matches |
| Change what the user sees | Also update `docs/guide/` (one page per tab) and `CHANGELOG.md`, `[Unreleased]` |
| Release | `docs/guide/releasing.md` |
| Change CI or the packages | `.github/workflows/`, `packaging/` |

Each crate has its own `AGENTS.md` with its modules, their ADRs and its tests.
`docs/archive/` is history. Do not work from it.

## Checks

CI runs these, and every commit passes them:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo nextest run --workspace --no-fail-fast --run-ignored all -E 'not test(/keyring_/)'
```

The `keyring_` tests need the OS credential store; CI skips them on Linux. Some ignored tests need
the network.

## Scratch space

Tests, experiments and extra builds go in the repo's git-ignored `tmp/` folder (extra cargo
dirs as `CARGO_TARGET_DIR=<repo>/tmp/<name>`). A worktree's normal build stays in its own
`target/`. Never put builds or large files in the `/tmp` scratchpad: it is RAM. Tell every agent
this in its prompt.

## Decisions

An ADR that changes what is kept, deleted or synced needs the user's explicit OK. Until then its
status is Proposed.
