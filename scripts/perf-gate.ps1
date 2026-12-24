# Curated opt-in performance checks. Run on an owned QA machine only.
param(
    [string]$Project = (Split-Path -Parent $PSScriptRoot),
    [switch]$DryRun
)
$ErrorActionPreference = 'Continue'
$env:NDR_RESOURCE_DIR = (Join-Path $Project 'Resources')
$steps = @(
    @{ Name = 'archive-decoder'; Args = @('test', '--release', '--locked', '--lib', 'archive::tests::batch398_archive_decoder_benchmark', '--', '--exact', '--ignored', '--nocapture', '--test-threads=1') },
    @{ Name = 'million-name-index'; Args = @('test', '--release', '--locked', '--lib', 'folder_tree::name_index::tests::million_fixed_gram_ab_benchmark', '--', '--exact', '--ignored', '--nocapture', '--test-threads=1') }
)
$outDir = Join-Path $Project 'target\perf-gate'
if (-not $DryRun) { New-Item -ItemType Directory -Path $outDir -Force | Out-Null }
$failed = 0
foreach ($step in $steps) {
    $display = "cargo " + ($step.Args -join ' ')
    if ($DryRun) { Write-Host "DRY-RUN [$($step.Name)] $display"; continue }
    $log = Join-Path $outDir "$($step.Name).log"
    Write-Host "RUN [$($step.Name)] $display"
    Push-Location $Project
    try { & cargo @($step.Args) 2>&1 | Tee-Object -FilePath $log | Select-Object -Last 25 } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { $failed++ ; Write-Host "PERF_FAILED $($step.Name)" } else { Write-Host "PERF_OK $($step.Name)" }
}
Write-Host "PERF_SUMMARY steps=$($steps.Count) failed=$failed"
if ($failed -gt 0) { exit 1 }
