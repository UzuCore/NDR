# Assemble a portable GitHub Actions release without touching the user's local
# D:\NDRworks\release folder or invoking the interactive desktop GUI smoke test.
# The optimized executable is built by the workflow before calling this script.
# Test switches describe optional validation already completed by the workflow.
# All temporary files are confined to the selected target subdirectory.
param(
    [string]$OutputDir = 'target/ci-release',
    [switch]$FullValidation,
    [switch]$LayoutAudit,
    [switch]$ArchiveBenchmark
)
$ErrorActionPreference = 'Stop'

$project = Split-Path -Parent $PSScriptRoot
$target = [IO.Path]::GetFullPath((Join-Path $project 'target'))
$output = [IO.Path]::GetFullPath((Join-Path $project $OutputDir))
$comparison = [StringComparison]::OrdinalIgnoreCase
if (-not $output.StartsWith($target.TrimEnd('\') + '\', $comparison)) {
    throw "CI output must be a subdirectory of target/: $output"
}
$binary = Join-Path $project 'target/release/ndr.exe'
if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
    throw "Optimized Windows executable missing: $binary"
}
# Files compiled only under #[cfg(test)] do not change the release EXE.
# Editing an integration test after building should not falsely mark the
# already-tested production executable stale.
$newestSource = Get-ChildItem (Join-Path $project 'src') -Recurse -File |
    Where-Object { $_.Name -notlike '*_tests.rs' -and $_.Name -ne 'tests.rs' } |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if ($newestSource.LastWriteTime -gt (Get-Item -LiteralPath $binary).LastWriteTime) {
    throw "NDR.exe predates source: $($newestSource.FullName)"
}

$required = @(
    'Resources/Colors/black.col',
    'Resources/Languages/ko.lang',
    'Resources/Languages/en.lang',
    'Resources/Skins/black/conf.ini',
    'Resources/Skins/black/toolbar-icons.png',
    'Resources/Skins/classic/conf.ini',
    'Resources/Skins/classic/toolbar-icons.png',
    'Resources/Skins/github/conf.ini',
    'Resources/Skins/github/toolbar-icons.png',
    'Resources/Tools/7zip/7za.exe',
    'Resources/Tools/7zip/Full/7z.exe',
    'Resources/Tools/7zip/Full/7z.dll',
    'Resources/complete.wav',
    'THIRD-PARTY-NOTICES.txt',
    'assets/winfsp-2.1.25156.msi'
)
# Verify exactly one shared eleven-icon atlas per style before packaging.
$toolbarRoot = Join-Path $project 'Resources/Skins/toolbar-sets'
$toolbarManifest = Get-Content -LiteralPath (Join-Path $toolbarRoot 'manifest.json') -Raw | ConvertFrom-Json
$toolbarOrder = 'back,forward,desktop,documents,pictures,music,videos,downloads,recyclebin,favorites,addpath'
if ($toolbarManifest.schema -ne 2 -or $toolbarManifest.order_version -ne 2 -or $toolbarManifest.sets.Count -ne 30 -or
    $toolbarManifest.cell[0] -ne 32 -or $toolbarManifest.cell[1] -ne 32 -or
    ($toolbarManifest.order -join ',') -cne $toolbarOrder) {
    throw 'Invalid shared toolbar concept manifest'
}
$atlasNames = @(Get-ChildItem -LiteralPath $toolbarRoot -File -Filter '*.png' | Select-Object -ExpandProperty Name)
if ($atlasNames.Count -ne 30) { throw 'Expected 30 shared toolbar atlases, no theme variants' }
for ($i = 1; $i -le 30; $i++) {
    $style = $toolbarManifest.sets[$i-1]
    $name = '{0:D2}.png' -f $i
    $asset = Join-Path $toolbarRoot $name
    $sourceId = if ($i -eq 1) { 25 } elseif ($i -le 25) { $i - 1 } else { $i }
    if ($style.id -ne $i -or $style.source_id -ne $sourceId -or $style.asset -cne $name -or $style.icons.Count -ne 11 -or
        ($style.icons.name -join ',') -cne $toolbarOrder -or
        ($atlasNames -cnotcontains $name) -or
        (Get-FileHash -LiteralPath $asset -Algorithm SHA256).Hash.ToLowerInvariant() -cne $style.sha256) {
        throw "Invalid shared toolbar atlas: $name"
    }
}
foreach ($file in $required) {
    $path = Join-Path $project $file
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Required redistributable file missing: $file"
    }
}

# The offline WinFsp driver installer is compiled into NDR.exe. Verify the
# checked-in redistributable before publishing a portable ZIP.
$winfspInstaller = Join-Path $project 'assets/winfsp-2.1.25156.msi'
$winfspExpected = '073A70E00F77423E34BED98B86E600DEF93393BA5822204FAC57A29324DB9F7A'
if ((Get-FileHash -LiteralPath $winfspInstaller -Algorithm SHA256).Hash -ne $winfspExpected) {
    throw 'Bundled WinFsp offline installer checksum does not match the trusted build asset'
}
$winfspSignature = Get-AuthenticodeSignature -LiteralPath $winfspInstaller
if ($winfspSignature.Status -ne 'Valid') {
    throw "Bundled WinFsp installer signature invalid: $($winfspSignature.Status)"
}

if (Test-Path -LiteralPath $output) {
    Remove-Item -LiteralPath $output -Recurse -Force
}
$stage = Join-Path $output '_stage'
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item -LiteralPath $binary -Destination (Join-Path $stage 'NDR.exe')
foreach ($folder in @('Colors', 'Languages', 'Skins', 'Tools')) {
    Copy-Item -LiteralPath (Join-Path $project "Resources/$folder") `
        -Destination (Join-Path $stage $folder) -Recurse
}
Copy-Item -LiteralPath (Join-Path $project 'Resources/complete.wav') `
    -Destination (Join-Path $stage 'complete.wav')
Copy-Item -LiteralPath (Join-Path $project 'THIRD-PARTY-NOTICES.txt') `
    -Destination (Join-Path $stage 'THIRD-PARTY-NOTICES.txt')

$stagedFiles = @(Get-ChildItem -LiteralPath $stage -File -Recurse)
if ($stagedFiles.Count -lt 75) {
    throw "Runtime package is incomplete: only $($stagedFiles.Count) files"
}

$zipPath = Join-Path $output 'NDR-windows-x64.zip'
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zipPath -CompressionLevel Optimal
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::OpenRead($zipPath)
try {
    $entries = @($zip.Entries | Where-Object { -not $_.FullName.EndsWith('/') })
    if ($entries.Count -ne $stagedFiles.Count) {
        throw "ZIP file count mismatch: zip=$($entries.Count) staged=$($stagedFiles.Count)"
    }
    foreach ($item in @('NDR.exe', 'Languages/ko.lang', 'Skins/black/conf.ini',
                       'Skins/black/toolbar-icons.png', 'Skins/classic/toolbar-icons.png',
                       'Tools/7zip/7za.exe', 'Tools/7zip/Full/7z.exe',
                       'Tools/7zip/Full/7z.dll', 'THIRD-PARTY-NOTICES.txt')) {
        # Windows PowerShell Compress-Archive writes backslash entry names.
        # Normalize separators when verifying cross-platform release payloads.
        if (-not ($entries | Where-Object { $_.FullName.Replace('\', '/') -eq $item })) {
            throw "Missing required file in ZIP: $item"
        }
    }
    $zipAtlases = @($entries | Where-Object { $_.FullName.Replace('\', '/') -like 'Skins/toolbar-sets/*.png' })
    if ($zipAtlases.Count -ne 30) { throw 'ZIP must contain exactly 30 shared toolbar atlases' }
    foreach ($style in $toolbarManifest.sets) {
        $name = 'Skins/toolbar-sets/' + $style.asset
        if (-not ($zipAtlases | Where-Object { $_.FullName.Replace('\', '/') -ceq $name })) {
            throw "Missing shared toolbar atlas in ZIP: $name"
        }
    }
    if (-not ($entries | Where-Object { $_.FullName.Replace('\', '/') -eq 'Skins/toolbar-sets/manifest.json' })) {
        throw 'Missing toolbar concept manifest in ZIP'
    }
    $archiveExecutable = $entries | Where-Object { $_.FullName -eq 'NDR.exe' } | Select-Object -First 1
    $stream = $archiveExecutable.Open()
    try {
        $sha = [Security.Cryptography.SHA256]::Create()
        try {
            $zipExeHash = ([BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant()
        } finally { $sha.Dispose() }
    } finally { $stream.Dispose() }
} finally { $zip.Dispose() }

$exeHash = (Get-FileHash -LiteralPath (Join-Path $stage 'NDR.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
if ($zipExeHash -ne $exeHash) {
    throw 'ZIP NDR.exe SHA-256 differs from the staged EXE'
}
$zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
@("$zipHash  NDR-windows-x64.zip") |
    Set-Content -LiteralPath (Join-Path $output 'SHA256SUMS.txt') -Encoding Ascii

$version = [regex]::Match((Get-Content -LiteralPath (Join-Path $project 'Cargo.toml') -Raw), '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
if (-not $version) { throw 'Could not parse Cargo.toml version' }
$commit = (& git -C $project rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or -not $commit) { throw 'Could not obtain Git commit' }
$rust = (& rustc --version).Trim()
if ($LASTEXITCODE -ne 0 -or -not $rust) { throw 'Could not obtain Rust version' }
$manifest = [ordered]@{
    version = $version
    commit = $commit
    target = 'x86_64-pc-windows-msvc'
    rustc = $rust
    utc = [DateTime]::UtcNow.ToString('o')
    filesInZip = $entries.Count
    zip = [ordered]@{ filename = 'NDR-windows-x64.zip'; bytes = (Get-Item $zipPath).Length; sha256 = $zipHash }
    exe = [ordered]@{ filename = 'NDR.exe (inside ZIP)'; bytes = (Get-Item (Join-Path $stage 'NDR.exe')).Length; sha256 = $exeHash }
}
$manifest | ConvertTo-Json -Depth 4 |
    Set-Content -LiteralPath (Join-Path $output 'build-manifest.json') -Encoding UTF8

$validationNotes = @(
    '- Optimized release compilation, runtime-resource checks and package-integrity verification: required.'
    $(if ($FullValidation) { '- Full Rust release test suite: passed.' } else { '- Full Rust release test suite: not run in this workflow.' })
    $(if ($LayoutAudit) { '- All shipped locale layouts: audit passed.' } else { '- Locale layout audit: not run in this workflow.' })
    $(if ($ArchiveBenchmark) { '- Archive decoder benchmark: passed.' } else { '- Archive decoder benchmark: not run in this workflow.' })
) -join "`n"

@"
# NDR Windows x64 automatic build

This release was built automatically from commit ``$commit`` using ``$rust``.

**Installation:** download and extract the **entire NDR-windows-x64.zip** to a folder, then run **NDR.exe** from inside that folder. Keep the included ``Colors``, ``Languages``, ``Skins``, ``Tools`` and ``complete.wav`` beside the executable. The executable is not distributed separately.

Build: ``$env:GITHUB_RUN_NUMBER`` | Cargo version: ``$version`` | Target: ``x86_64-pc-windows-msvc``

- Complete portable package: **NDR-windows-x64.zip** ($($entries.Count) files)
- WinFsp is optional for ordinary file management. Opening a file within an encrypted folder requires its system driver. On first use, NDR offers to install the digitally signed WinFsp MSI that is embedded in **NDR.exe**: no separate download is necessary, but Windows administrator approval is required. If installation is declined, encrypted-file external opening is unavailable until WinFsp is installed.
- Verify package integrity using the SHA-256 checksum recorded by the workflow
- Original license notices and bundled 7zip+ license files are inside the ZIP.

## Workflow validation

$validationNotes

Optional user-owned archive/ISO fixtures are not included in public CI.
"@ | Set-Content -LiteralPath (Join-Path $output 'RELEASE-NOTES.md') -Encoding UTF8

Remove-Item -LiteralPath $stage -Recurse -Force
Write-Host "CI_PACKAGE_OK files=$($entries.Count)"
Write-Host "NDR_EXE_SHA256 $exeHash"
Write-Host "NDR_ZIP_SHA256 $zipHash"
Write-Host "CI_PACKAGE_OUTPUT $output"
