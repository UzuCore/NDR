# Security and data-protection model

## Trust boundaries

- **Local filesystem**: NDR treats paths as untrusted input. Reparse points are
  never followed by recursive delete, archive snapshot or protection scans.
  Destructive operations open handles with exact flags and re-check identity
  where practical.
- **Encrypted containers (`.ndr`)**: WinFsp is an optional experimental feature.
  The container header/index/data records are authenticated; the vault tracks
  its backing file identity and rejects commits after the container is removed,
  replaced or delete-pending. Plaintext staged/decoded data is confined to
  owned temporary directories and cleared on best-effort cleanup.
- **Archives**: archive tools run with stdin passwords (not command-line
  arguments where avoidable). Extraction stages into an owned temporary tree,
  validates member names, and publishes only after integrity checks. Move to
  Archive uses verified receipts for permanent deletion; Recycle Bin mode uses
  the Windows Recycle Bin operation instead.
- **Updates**: update metadata is fetched over HTTPS, the release asset size
  and SHA-256 digest are checked against the release manifest, and installation
  preserves user settings. The updater never trusts a URL prefix alone.

## Residual risks and rules

- **TOCTOU window**: overwrite revalidation checks the destination identity,
  size, timestamps and attributes immediately before replacement, but Windows
  `MoveFileExW` still operates by pathname. A concurrent process that replaces
  the destination between the final check and the move can still race the
  commit. Keep the check immediately adjacent to the replacement and avoid
  weakening identity checks.
- **Path aliases**: junctions, symlinks, 8.3 short names and drive-relative
  forms must be normalized through `path_identity` helpers. `safe_relative`
  rejects drive prefixes, `.` and `..`; new code must use it for relative
  archive/compare paths.
- **Case sensitivity**: do not collapse paths with `to_lowercase()` for
  identity decisions. Use `path_identity::same_path` / `is_within` so
  case-sensitive NTFS siblings remain distinct.
- **Passwords**: never log passwords, include them in diagnostics, or place
  them on process command lines when stdin is available.
- **Fixtures**: never point QA fixture environment variables at user data;
  fixtures own and remove only their own paths.

## Dependency hygiene

Run `powershell -ExecutionPolicy Bypass -File scripts/dependency-audit.ps1`
before releases when network access is available. The script checks the locked
dependency tree, reports duplicate versions, runs `cargo audit` when installed,
and writes a metadata summary under `target/dependency-audit/`. Vendored
patches (`vendor/egui_glow/NDR-PATCH.txt`) and bundled tools (`Resources/Tools/7zip`)
must keep their license notices and patch descriptions current.
