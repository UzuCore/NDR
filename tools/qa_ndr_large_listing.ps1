# Run the actual application against an explicitly owned large local fixture.
# Non-foreground smoke mode, separate profile and no mutations of the listing.
param([Parameter(Mandatory=$true)][string]$Exe,
      [Parameter(Mandatory=$true)][string]$Fixture,
      [ValidateRange(1,1000000)][int]$Expected=1000000,
      [ValidateRange(10,300)][int]$Seconds=60,
      [ValidateSet("Auto","Details","Names","Thumbnails")][string]$ViewStyle="Auto",[switch]$SameFolder)
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
$Exe=(Resolve-Path -LiteralPath $Exe).Path
$candidateHash=(Get-FileHash -LiteralPath $Exe).Hash
$Fixture=(Resolve-Path -LiteralPath $Fixture).Path
$target=(Resolve-Path -LiteralPath (Join-Path $root 'target')).Path+'\'
if(-not $Exe.StartsWith($target,[StringComparison]::OrdinalIgnoreCase) -or -not $Fixture.StartsWith($target,[StringComparison]::OrdinalIgnoreCase)){throw 'Use isolated target executable and fixture'}
$mark=Get-Content -LiteralPath (Join-Path $Fixture 'owner.json') -Raw|ConvertFrom-Json
if($mark.owner -cne 'NDR-batch2080-fixture'){throw 'Owned fixture marker missing'}
$left=Join-Path $Fixture 'list';$right=Join-Path $Fixture 'empty'
foreach($p in @($left,$right)){
    $item=Get-Item -LiteralPath $p
    if(-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)){throw 'Invalid fixture directory'}
}
if($SameFolder){$right=$left}
$qa=Join-Path $root ('target\large-list-qa\'+[guid]::NewGuid().ToString('N'))
$profile=Join-Path $qa 'profile'
New-Item -ItemType Directory -Path $profile -Force|Out-Null
@{Language='en';Theme='GitHub';UseSingleInstance=$false;DualPaneMode=$true;ShowIcons=$true;CheckForUpdatesOnStartup=$false;LeftViewStyle=$ViewStyle;RightViewStyle=$ViewStyle}|ConvertTo-Json|Set-Content -LiteralPath (Join-Path $profile 'settings.json') -Encoding UTF8
$report=Join-Path $qa 'ndr-report.json'
$env:NDR_RESOURCE_DIR=if(Test-Path -LiteralPath (Join-Path (Split-Path -Parent $Exe) 'Languages')){Split-Path -Parent $Exe}else{Join-Path $root 'Resources'}
$app=$null
$peakPrivate=0L;$peakWorking=0L;$samples=0;$lastPrivate=0L
try{
    $app=Start-Process -FilePath $Exe -ArgumentList @('--profile',('"'+$profile+'"'),'--left',('"'+$left+'"'),'--right',('"'+$right+'"'),'--language','en','--smoke-seconds',[string]$Seconds,'--smoke-size','1024','640','--report',('"'+$report+'"')) -PassThru
    $start=[Diagnostics.Stopwatch]::StartNew()
    while(-not $app.HasExited){
        $app.Refresh()
        if($app.HasExited){break}
        $peakPrivate=[Math]::Max($peakPrivate,$app.PrivateMemorySize64)
        $lastPrivate=$app.PrivateMemorySize64
        $peakWorking=[Math]::Max($peakWorking,$app.WorkingSet64)
        $samples++
        if($start.Elapsed.TotalSeconds -gt $Seconds+30){throw 'Large-list smoke exceeded bounded runtime'}
        Start-Sleep -Milliseconds 200
    }
    if($app.ExitCode -ne 0){throw "NDR exit $($app.ExitCode)"}
    if((Get-FileHash -LiteralPath $Exe).Hash -ne $candidateHash){throw 'Candidate changed during large-list QA'}
    $r=Get-Content -LiteralPath $report -Raw|ConvertFrom-Json
    $last=@($r.listingTrace|Where-Object {$_.pane -eq 0})|Select-Object -Last 1
    $painted=$null -ne $last -and [long]$last.drawCompleteUnixUs -gt 0 -and [long]$last.drawCompleteUnixUs -ge [long]$last.applyUnixUs
    $passed=(!$r.leftError -and !$r.rightError -and !$r.leftLoading -and !$r.rightLoading -and !$r.foreground -and $r.paneSummary[0].files -eq $Expected -and $r.leftCount -eq ($Expected+1) -and $last.count -eq ($Expected+1) -and $painted -and $r.frames -gt 0 -and $samples -gt 0)
    if($SameFolder){$passed=$passed -and $r.paneSummary[1].files -eq $Expected -and $r.rightCount -eq ($Expected+1)}
    $result=[ordered]@{sameFolder=$SameFolder.IsPresent;sharedEntryRows=$r.sharedEntryRows;viewStyle=$ViewStyle;status=if($passed){'PASS'}else{'FAIL'};expected=$Expected;leftCount=$r.leftCount;files=$r.paneSummary[0].files;firstListingMs=$r.firstListingMs[0];loadedMs=$r.loadedMs;lastListingPainted=$painted;lastApplyToPaintMs=if($painted){([long]$last.drawCompleteUnixUs-[long]$last.applyUnixUs)/1000}else{$null};leftError=$r.leftError;leftLoading=$r.leftLoading;foreground=$r.foreground;frames=$r.frames;slowestFrameMs=$r.slowestFrameMs;initialMaxFrameMs=$r.initialMaxFrameMs;timingColumns=$r.listingTimingColumns;leftTimingUs=$r.listingTimingUs[0];leftListingApplications=@($r.listingTrace|Where-Object {$_.pane -eq 0}).Count;driveRows=$r.leftDrives;cache=$r.listingCache;settledPrivateMiB=$lastPrivate/1MB;peakPrivateMiB=$peakPrivate/1MB;peakWorkingSetMiB=$peakWorking/1MB;samples=$samples;candidateSha256=(Get-FileHash -LiteralPath $Exe).Hash;report=$report}
    $result|ConvertTo-Json -Depth 6|Set-Content -LiteralPath (Join-Path $qa 'report.json') -Encoding UTF8
    $result|ConvertTo-Json -Depth 6
    if(-not $passed){exit 1}
}finally{
    if($app){
        $app.Refresh()
        if(-not $app.HasExited -and $app.Path -ieq $Exe){
            $null=$app.CloseMainWindow()
            if(-not $app.WaitForExit(3000)){Stop-Process -Id $app.Id}
        }
    }
}
