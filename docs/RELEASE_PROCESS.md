# Release process

NDR uses the manually dispatched `Windows build and release` workflow
(`.github/workflows/windows-release.yml`) on `main`. Pushing does not publish.

**Bug-fix policy:** when the change is a bug fix rather than a new feature or
improvement, complete local verification, commit and push, then immediately
dispatch the standard release workflow (`publish_release=true`), verify the
published assets, install the verified executable to `D:\NDR` and confirm the
running hash. Feature/improvement changes wait for an explicit release request.

## Standard release

1. Verify the change locally:
   - `cargo check --locked --all-targets`
   - `cargo test --locked --tests -- --test-threads=4` with `NDR_RESOURCE_DIR`
     pointing at `Resources`
   - `cargo fmt`, `git diff --check`, Clippy correctness check
2. Commit the tracked source/test changes and push to `origin/main` (and the
   working feature branch if used). Do not commit untracked local handoff
   files unless explicitly intended.
3. Dispatch the workflow:
   `gh workflow run windows-release.yml --ref main -f publish_release=true`
   (add `-f full_validation=true` when a full CI validation run is required).
4. Wait for the run to complete successfully. The workflow packages the ZIP,
   generates `RELEASE-NOTES.md` with the commit list since the previous
   `build-*` tag, publishes `build-<run_number>`, and re-downloads the assets
   to verify their hashes.
5. Verify the public release:
   - tag commit equals the pushed commit;
   - downloaded ZIP/manifest/EXE hashes match the manifest;
   - ZIP entry count matches `filesInZip` and runtime resources match the
     installed copy;
   - run isolated ko/en smoke tests with the extracted executable.
6. Install the verified executable to `D:\NDR` per `AGENTS.md`: stop only the
   verified installed NDR process, back up the previous EXE and settings to
   `release\old\build<N>-before-<N+1>-<timestamp>`, replace the EXE, verify the
   settings hash is unchanged, relaunch and confirm the running path/hash.
7. Record the release in `HANDOFF_LATEST.md` and archive release notes under
   `docs/releases/`.

## Weekly validation

A weekly `schedule` run executes the full Rust release suite, the 40-language
locale layout audit and the million-node name-index benchmark. Scheduled runs
upload artifacts but never publish a release.

## Fixture-gated QA

The ordinary suite cannot create WinFsp mounts, WSL distributions or
million-file directories on shared runners. Use `scripts/qa-nightly.ps1` on an
owned QA machine before a release and report missing fixture groups as
`QA_SKIPPED`, never as passed. See `docs/QA_MATRIX.md`.

## Release notes

`scripts/release-notes.ps1` generates user-facing notes from the commit log
between the previous `build-*` tag and the release commit. It is invoked by
`scripts/package-ci.ps1`; keep commit subjects descriptive so the generated
changelog is useful. Hand-written release notes can be archived in
`docs/releases/RELEASE-NOTES-build-<N>.md`.
