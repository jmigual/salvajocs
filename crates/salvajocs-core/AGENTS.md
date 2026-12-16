# AGENTS.md: salvajocs-core

All logic, with no GUI. Published as a library, so its public API counts: see ADR-0001 for errors,
`#[non_exhaustive]` and dependencies. ADRs are in `../../docs/adrs/`.

| Module in `src/` | Job | ADRs |
| --- | --- | --- |
| `manifest` | The ludusavi manifest: fetch, cache, merge custom games | 0008, 0011, 0016 |
| `prefix`, `launcher` | Find Steam roots and Wine prefixes | 0007, 0017, 0023 |
| `layout`, `slug` | Semantic bases, path templates, the snapshot format | 0004, 0005, 0018 |
| `scan` | Find each game's files and registry keys on this PC | 0004, 0006, 0007, 0008 |
| `selection` | What to back up per game | 0014 |
| `registry` | Registry keys on Wine and Windows | 0006, 0026 |
| `storage` | The repository; the only module that names rustic types | 0003, 0037 |
| `changes` | Compare files with a snapshot | 0018, 0021, 0024 |
| `sync` | Where this PC stands against the newest backup | 0035 |
| `backup` | Stage games and store them | 0004, 0010, 0035, 0037 |
| `retention` | Forget old backups | 0015, 0034 |
| `restore`, `crossbuild` | Plan and run a restore, also from the other OS | 0005, 0011, 0020, 0036 |
| `custom_games` | Custom games in the repository | 0028, 0029, 0030 |
| `config`, `secret` | `config.yaml` and the OS keyring | 0009 |
| `stats` | Figures and sort order of the game lists | 0027, 0032 |
| `uplink` | How fast this PC uploads | 0037 |
| `update` | Self-update download and checks | 0013, 0022 |
| `instance`, `fsutil` | One app at a time; small state files | |

Tests are beside the code, in `src/<module>/tests.rs`. Sample data is in `tests/fixtures/`.

```sh
cargo nextest run -p salvajocs-core -E 'test(/^backup::/)'
```
