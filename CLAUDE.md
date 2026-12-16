@AGENTS.md

## GUI tests (crates/salvajocs-gui)

- Drive the harness with `run_until`, `run_settled` or `harness.step()` (helpers in
  `tests/common/mod.rs`). Never call plain `Harness::run` while a job is in flight: a running job
  keeps asking for redraws, so `run` panics or flakes.
- `State::save_config` is the only code that writes the config file. It runs in the background
  and queues a second save if one is running. Do not call `AppConfig::save` from the GUI.
- Tests never hit the network or the real system: inject through the `Env` seam (`src/env.rs`;
  `env_with` in `tests/common`).
