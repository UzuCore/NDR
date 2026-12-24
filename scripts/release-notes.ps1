# Generate user-facing release notes for a portable NDR build.
# Called by package-ci.ps1 during the GitHub Actions release workflow.
param(
    [Parameter(Mandatory = $true)][string]$OutputPath,
    [string]$Project = (Split-Path -Parent $PSScriptRoot),
    [string]$BuildNumber = $env:GITHUB_RUN_NUMBER,
    [string]$Commit = '',
    [string]$RustVersion = '',
    [string]$Version = '',
    [int]$FileCount = 0,
    [string]$ValidationNotes = ''
)
$ErrorActionPreference = 'Stop'
if (-not $Commit) { $Commit = (& git -C $Project rev-parse HEAD).Trim() }
if ($LASTEXITCODE -ne 0 -or -not $Commit) { throw 'Could not obtain Git commit for release notes' }
if (-not $RustVersion) { $RustVersion = (& rustc --version).Trim() }
if (-not $Version) {
    $Version = [regex]::Match((Get-Content -LiteralPath (Join-Path $Project 'Cargo.toml') -Raw), '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
}
if (-not $BuildNumber) { $BuildNumber = 'local' }

# Pick the newest release tag that is not the commit being packaged. Tags are
# sorted by version so re-runs of the same build do not diff against themselves.
$previous = $null
$tags = @(& git -C $Project tag --list 'build-*' --sort=-version:refname 2>$null)
foreach ($tag in $tags) {
    if (-not $tag) { continue }
    $tagSha = (& git -C $Project rev-list -n 1 $tag 2>$null).Trim()
    if ($LASTEXITCODE -eq 0 -and $tagSha -and $tagSha -ne $Commit) {
        $previous = $tag
        break
    }
}
$range = if ($previous) { "$previous..$Commit" } else { $Commit }
$commitLines = @(& git -C $Project log --no-merges --pretty=format:'- %s (%h)' $range 2>$null | Where-Object { $_ })
$totalCommits = $commitLines.Count
$maxCommits = 80
$truncated = $totalCommits -gt $maxCommits
if ($truncated) { $commitLines = $commitLines[0..($maxCommits - 1)] }
$changesTitle = if ($previous) { "Changes since $previous" } else { 'Changes' }
$changes = if ($commitLines.Count -gt 0) { ($commitLines -join "`n") } else { '- No source changes recorded.' }
if ($truncated) { $changes += "`n- ... and $($totalCommits - $maxCommits) more commits; see the full commit history." }

$notes = @"
# NDR Windows x64 - build-$BuildNumber

Built from commit ``$Commit`` using ``$RustVersion``.

**Installation:** download and extract the **entire NDR-windows-x64.zip** to a folder, then run **NDR.exe** from inside that folder. Keep the included ``Colors``, ``Languages``, ``Skins``, ``Tools`` and ``complete.wav`` beside the executable. The executable is not distributed separately.

Build: ``$BuildNumber`` | Cargo version: ``$Version`` | Target: ``x86_64-pc-windows-msvc``

## $changesTitle

$changes

## Package

- Complete portable package: **NDR-windows-x64.zip** ($FileCount files)
- WinFsp is optional for ordinary file management. Opening a file within an encrypted folder requires its system driver. On first use, NDR offers to install the digitally signed WinFsp MSI that is embedded in **NDR.exe**: no separate download is necessary, but Windows administrator approval is required. If installation is declined, encrypted-file external opening is unavailable until WinFsp is installed.
- Verify package integrity using the SHA-256 checksum recorded by the workflow.
- Original license notices and bundled 7zip+ license files are inside the ZIP.

## Workflow validation

$ValidationNotes

Optional user-owned archive/ISO fixtures are not included in public CI.
"@
Set-Content -LiteralPath $OutputPath -Value $notes -Encoding UTF8
