# Performance measurement policy

NDR has many opt-in ignored benchmarks because their timings depend on owned
fixtures and machine load. Keep them reproducible and scoped:

- State the operation being measured (listing, sort, selection, field layout,
  archive decode, vault commit, etc.) and the fixture size.
- Use isolated owned fixtures and report both baseline and candidate on the
  same machine; do not compare unrelated runs as a speedup claim.
- Pure optimization changes need a measured improvement of at least 10% for
  the targeted operation before acceptance; retain fallback paths for mixed
  inputs.
- Report whole-app behavior separately from microbenchmarks. A field-layout
  or archive-decoder microbenchmark is not an end-to-end startup or listing
  speedup claim.

## Existing benchmark entry points

| Area | Test / script |
| --- | --- |
| Archive decoder | `archive::tests::batch398_archive_decoder_benchmark` (`--ignored`) |
| F10 name index | `folder_tree::name_index::tests::million_fixed_gram_ab_benchmark` (also in weekly CI) |
| F10 coverage | `folder_snapshot` ignored benchmarks with `NDR_F10_QA_COVERAGE` |
| Filesystem copy/replace | `fsops` ignored A/B benchmarks with owned fixtures |
| UI thumbnail layout | `ui::thumbnail_layout::tests` ignored GDI A/B benchmarks |

Run `scripts/perf-gate.ps1 -DryRun` to list the curated commands, or run
`scripts/perf-gate.ps1` on an owned QA machine to execute them in release mode
and save a timestamped summary under `target/perf-gate/`.

Open performance investigations remain tracked in `HANDOFF_LATEST.md`: cold
first-frame spikes, repeated live folder-worker CPU and real SMB behavior.
