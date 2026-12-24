# Dependency hygiene helper for release preparation.
param(
    [string]$Project = (Split-Path -Parent $PSScriptRoot),
    [switch]$DryRun
)
$ErrorActionPreference = 'Continue'
$outDir = Join-Path $Project 'target\dependency-audit'
if (-not $DryRun) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }

Write-Host 'DEPENDENCY_TREE_DUPLICATES'
$duplicates = @(& cargo tree --manifest-path (Join-Path $Project 'Cargo.toml') --locked --duplicates 2>&1)
if ($LASTEXITCODE -ne 0) { throw 'cargo tree --locked --duplicates failed' }
$duplicates | Select-Object -First 40 | ForEach-Object { Write-Host $_ }
if (-not $DryRun) { $duplicates | Set-Content -LiteralPath (Join-Path $outDir 'duplicates.txt') -Encoding UTF8 }

$metadataPath = Join-Path $outDir 'cargo-metadata.json'
if (-not $DryRun) {
    & cargo metadata --manifest-path (Join-Path $Project 'Cargo.toml') --locked --format-version 1 --no-deps | Set-Content -LiteralPath $metadataPath -Encoding UTF8
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    Write-Host "DEPENDENCY_METADATA $metadataPath"
}

$audit = Get-Command cargo-audit -ErrorAction SilentlyContinue
if ($audit) {
    Write-Host 'RUN cargo audit'
    if (-not $DryRun) {
        Push-Location $Project
        try { & cargo audit 2>&1 | Tee-Object -FilePath (Join-Path $outDir 'cargo-audit.txt') | Select-Object -Last 30 } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { Write-Warning 'cargo audit reported advisories; review target/dependency-audit/cargo-audit.txt' }
    }
} else {
    Write-Host 'SKIP cargo-audit not installed (install with: cargo install cargo-audit)'
}
Write-Host 'DEPENDENCY_AUDIT_DONE'
