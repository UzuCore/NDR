# Nightly/manual QA entry point for checks that need owned fixtures or the
# optimized build. Safe to run locally: missing fixture groups are reported as
# SKIPPED with the environment variable needed to enable them.
param(
    [string]$Project = (Split-Path -Parent $PSScriptRoot),
    [switch]$SkipFullTests,
    [switch]$DryRun
)
$ErrorActionPreference = 'Continue'
$env:NDR_RESOURCE_DIR = (Join-Path $Project 'Resources')
$failures = New-Object System.Collections.Generic.List[string]
$ran = New-Object System.Collections.Generic.List[string]
$skipped = New-Object System.Collections.Generic.List[string]

function Invoke-QaStep([string]$Name, [string[]]$Arguments) {
    $display = "cargo " + ($Arguments -join ' ')
    if ($DryRun) {
        Write-Host "DRY-RUN [$Name] $display"
        return
    }
    Write-Host "RUN [$Name] $display"
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) {
        $failures.Add($Name)
    } else {
        $ran.Add($Name)
    }
}

if (-not $SkipFullTests) {
    Invoke-QaStep 'full-release-suite' @('test', '--release', '--locked', '--features', 'layout-audit')
    Invoke-QaStep 'locale-layout-audit' @('test', '--release', '--locked', '--features', 'layout-audit', '--bin', 'ndr', 'all_locale_dialog_layout_sweep', '--', '--ignored', '--nocapture', '--test-threads=1')
} else {
    $skipped.Add('full-release-suite (SkipFullTests)')
}

# Fixture-gated integration groups. These are intentionally ignored in the
# ordinary suite because they create large or system-level fixtures.
$fixtureGroups = @(
    @{ Name = 'winfsp-vault'; Env = 'NDR_QA_VAULT_ROOT'; Args = @('test', '--release', '--locked', '--features', 'layout-audit', '--bin', 'ndr', 'vault_winfsp', '--', '--ignored', '--nocapture', '--test-threads=1') },
    @{ Name = 'wsl-io'; Env = 'NDR_WSL_IO_FIXTURE'; Args = @('test', '--release', '--locked', '--features', 'layout-audit', 'wsl', '--', '--ignored', '--nocapture', '--test-threads=1') },
    @{ Name = 'f10-coverage'; Env = 'NDR_F10_QA_COVERAGE'; Args = @('test', '--release', '--locked', '--features', 'layout-audit', 'folder_snapshot', '--', '--ignored', '--nocapture', '--test-threads=1') }
)
foreach ($group in $fixtureGroups) {
    $value = [Environment]::GetEnvironmentVariable($group.Env)
    if ([string]::IsNullOrWhiteSpace($value)) {
        $skipped.Add("$($group.Name) (set $($group.Env))")
        continue
    }
    Invoke-QaStep $group.Name $group.Args
}

Write-Host "QA_SUMMARY ran=$($ran.Count) failed=$($failures.Count) skipped=$($skipped.Count)"
foreach ($name in $ran) { Write-Host "QA_RAN $name" }
foreach ($name in $skipped) { Write-Host "QA_SKIPPED $name" }
foreach ($name in $failures) { Write-Host "QA_FAILED $name" }
if ($failures.Count -gt 0) { exit 1 }
