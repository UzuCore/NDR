# QA matrix and ignored-test policy

The ordinary suite (`cargo test --locked --tests`) runs on every change and
covers the pure engine, archive, filesystem, vault and UI regressions. The
ignored tests fall into two groups:

1. **Performance/benchmark fixtures** — opt-in A/B measurements that need an
   owned directory or large fixture. They are run when a performance change is
   evaluated; they are not a blanket pass/fail gate on shared runners.
2. **System integration fixtures** — WinFsp mounts, WSL distributions, remote
   FTP/SFTP fixtures, million-file directories. They require environment
   variables pointing at owned, disposable fixtures.

## Fixture groups

| Group | Required environment | Typical command |
| --- | --- | --- |
| WinFsp vault | `NDR_QA_VAULT_ROOT` | `cargo test --release --locked --features layout-audit --bin ndr vault_winfsp -- --ignored --nocapture --test-threads=1` |
| WSL I/O | `NDR_WSL_IO_FIXTURE` | `cargo test --release --locked --features layout-audit wsl -- --ignored --nocapture --test-threads=1` |
| F10 coverage | `NDR_F10_QA_COVERAGE` | `cargo test --release --locked --features layout-audit folder_snapshot -- --ignored --nocapture --test-threads=1` |
| F10 WSL tree | `NDR_F10_QA_ROOT` | `cargo test --release --locked --features layout-audit f10_ -- --ignored --nocapture --test-threads=1` |
| Archive/ISO corpus | `NDR_ARCHIVE_QA_ROOT` (owned fixtures) | `cargo test --release --locked archive -- --ignored --nocapture --test-threads=1` |

## Nightly / pre-release procedure

- GitHub Actions runs a weekly `schedule` build with full validation: complete
  Rust release suite, 40-language locale layout audit and the million-node name
  index benchmark. Scheduled runs do not publish a release.
- Run `powershell -ExecutionPolicy Bypass -File scripts/qa-nightly.ps1 -DryRun`
  on a QA machine to see which fixture groups are enabled.
- Run `powershell -ExecutionPolicy Bypass -File scripts/qa-nightly.ps1` to run
  the full release suite plus every fixture group whose environment variable is
  set. Missing groups are printed as `QA_SKIPPED`; do not report them as
  passed.
- Before a public release, at least one QA machine must run the WinFsp vault,
  WSL and F10 groups against owned fixtures and attach the output summary.
  Performance changes still need a measured comparison; see
  `docs/PERFORMANCE.md`.

Never point fixture variables at user data. Cleanup is the fixture owner's
responsibility; the test fixtures create and remove only their own paths.
