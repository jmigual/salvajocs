# AGENTS.md: salvajocs (the app)

Only egui code; logic goes to `../salvajocs-core`. ADR-0002 applies to every change here. ADRs are
in `../../docs/adrs/`.

| In `src/` | Job | ADRs |
| --- | --- | --- |
| `app` | The window, its startup stages and dialogs | 0002 |
| `startup`, `first_run`, `prompt` | Open the repository, create one, ask for secrets | 0003, 0009 |
| `state` | What every screen shares: config, open repository, notices | 0028, 0029 |
| `env` | The seam to the system, which tests replace | |
| `job` | `Job<T>`: work off the UI thread | 0002 |
| `title_bar`, `status_bar`, `theme`, `widgets` | Bars, look, shared controls | |
| `update`, `instance` | Update notice; the window of a second instance | 0013, 0022 |
| `tabs/backup/` | Scan, preview, choices, the run, its progress and results | 0014, 0018, 0035, 0037 |
| `tabs/restore/` | Pick, plan, run, batch, delete | 0005, 0019, 0020, 0025, 0033, 0036 |
| `tabs/custom_games/` | Edit custom games, accept those of other PCs | 0016, 0028, 0030 |
| `tabs/settings/` | Repository, old backups, roots, about | 0009, 0015, 0017 |
| `tabs/mapping.rs` | The folder dialog for the other OS's build | 0011, 0021 |
| `tabs/tree.rs`, `details.rs`, `search.rs`, `sort.rs`, `space.rs` | Shared by the tabs | 0024, 0025, 0027, 0031 |

Long work runs in a `Job`, never on the UI thread.

## Tests

Tests of one module are in `src/<module>/tests.rs`. Tests of the whole window are in `tests/`, one
file per tab. `tests/appearance.rs` renders the README screenshots.

- Drive the harness with `run_until`, `run_settled` or `harness.step()` (helpers in
  `tests/common/mod.rs`). Never call plain `Harness::run` while a job is in flight: a running job
  keeps asking for redraws, so `run` panics or flakes.
- `State::save_config` is the only code that writes the config file. It runs in the background
  and queues a second save if one is running. Do not call `AppConfig::save` from the GUI.
- Tests never hit the network or the real system: inject through the `Env` seam (`src/env.rs`;
  `env_with` in `tests/common`).
