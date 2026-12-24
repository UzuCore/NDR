# NDR architecture overview

NDR is a Windows x64 dual-pane file manager built as a Rust workspace with two
crates in one package:

- `src/lib.rs` — the `ndr` library: engine and Windows-facing services.
- `src/main.rs` + `src/ui/` — the egui/glow desktop application and its native
  Windows shell integration.

## Library modules

| Module | Responsibility |
| --- | --- |
| `fsops` | Worker-thread copy/move/delete/replace engine, conflict protocol, protection checks, transfer receipts. Submodules: `protected_delete` (pre-delete scan), `tests`, `safety_tests`, `optimized_delete_tests`. |
| `archive` | Bundled 7zip+ command orchestration, staging, verified move receipts, artifact-family publication, extraction. Submodules: `tests`, `safety_tests`, `regression_tests`, `interactive_tests`, `entry_tests`, `configured_tests`. |
| `split` | Split/join, split metadata, streaming text join with ANSI/UTF-8/UTF-16 handling. |
| `vault` | Authenticated encrypted `.ndr` container format, streaming records, index transactions, mount forks and backing-identity checks. |
| `folder_compare`, `folder_snapshot`, `folder_tree`, `folder_index`, `folder_journal`, `folder_cache` | Comparison/synchronization, persistent F10 coverage, tree model, name index and folder-size cache. |
| `listing`, `listing_cache`, `names`, `path_identity` | Directory listing, cache/watch invalidation, Windows name rules and shared path identity/case rules. |
| `remote`, `remote/*` | FTP/FTPS/SFTP protocol handling and remote pane service. |
| `native`, `shell_menu`, `shell_tree`, `msgbox`, `styles`, `compat` | Win32 shell, menu, font/GDI, clipboard, dialog compatibility helpers. |
| `update`, `settings`, `cache`, `lifecycle`, `commands` | Update manifest/download verification, settings persistence, cache retention and startup/shutdown lifecycle. |

## UI layer

`src/ui/mod.rs` owns the `App` state and routes async results to panes. Pane
state, commands, file operations, dialogs and editors live in focused
`ui/*` modules. Long-running filesystem/archive/listing work runs on worker
threads and communicates through `Event`/`AsyncResult` messages; the UI thread
only applies validated results.

## Shared invariants

- **Path identity**: use `path_identity::same_path`, `is_within` and
  `safe_relative` instead of ad-hoc `to_lowercase()` path comparisons. Existing
  paths are resolved so case-sensitive NTFS siblings stay distinct.
- **No-follow safety**: reparse points are never traversed by delete, archive
  snapshot or protection scans.
- **Verified destructive moves**: move-to-archive and folder replacement use
  opened handles, object identity and byte/metadata receipts before deleting
  originals. Recycle Bin handling remains separate from permanent deletion.
- **Cancellation**: worker operations check the shared `AtomicBool` and must
  not publish partial output after an operator cancel.
- **Release integrity**: every package is built by CI, manifest/hash verified,
  smoke-tested in isolation and installed only after matching the published
  executable hash.
