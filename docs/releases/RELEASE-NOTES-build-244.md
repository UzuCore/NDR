# NDR Windows x64 - build-244

Built from commit `606dd9e9c64ec35fd800489f0530f03a4341aadb` using `rustc 1.101.0 (4fe83d837 2026-12-22)`.

**Installation:** download and extract the **entire NDR-windows-x64.zip** to a folder, then run **NDR.exe** from inside that folder. Keep the included `Colors`, `Languages`, `Skins`, `Tools` and `complete.wav` beside the executable. The executable is not distributed separately.

Build: `244` | Cargo version: `1.0.0` | Target: `x86_64-pc-windows-msvc`

## Changes since build-242

- Force explicit refresh to rescan folder sizes and cap retry backoff (606dd9e)
- Add weekly CI validation, release notes automation and QA docs (db6348a)

## Package

- Complete portable package: **NDR-windows-x64.zip** (145 files)
- WinFsp is optional for ordinary file management. Opening a file within an encrypted folder requires its system driver. On first use, NDR offers to install the digitally signed WinFsp MSI that is embedded in **NDR.exe**: no separate download is necessary, but Windows administrator approval is required. If installation is declined, encrypted-file external opening is unavailable until WinFsp is installed.
- Verify package integrity using the SHA-256 checksum recorded by the workflow.
- Original license notices and bundled 7zip+ license files are inside the ZIP.

## Workflow validation

- Optimized release compilation, runtime-resource checks and package-integrity verification: required.
- Full Rust release test suite: not run in this workflow.
- Locale layout audit: not run in this workflow.
- Archive decoder benchmark: not run in this workflow.

Optional user-owned archive/ISO fixtures are not included in public CI.

