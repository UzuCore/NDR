# Run an allocation-audit feature build in an isolated profile. No UIA or global keyboard/mouse input.
param([Parameter(Mandatory=$true)][string]$Exe,[ValidateRange(1,1000)][int]$Cycles=100,[switch]$RedrawOnly,[ValidateRange(250,10000)][int]$PeriodMs=750)
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
$Exe=(Resolve-Path -LiteralPath $Exe).Path
if(-not $Exe.StartsWith((Join-Path $root 'target')+'\',[StringComparison]::OrdinalIgnoreCase)){throw 'Use a feature build in the source target directory'}
$qa=Join-Path $root ('target\allocation-qa\'+[guid]::NewGuid().ToString('N'))
$profile=Join-Path $qa 'profile'
$left=Join-Path $qa 'left'
$right=Join-Path $qa 'right'
New-Item -ItemType Directory -Path $profile,$left,$right -Force|Out-Null
$sourceHash=(Get-FileHash -LiteralPath $Exe).Hash
$copy=Join-Path $qa 'ndr.exe'
Copy-Item -LiteralPath $Exe -Destination $copy
if((Get-FileHash -LiteralPath $Exe).Hash -ne $sourceHash -or (Get-FileHash -LiteralPath $copy).Hash -ne $sourceHash){throw 'Candidate changed while copying'}
$Exe=$copy
@{Language='en';Theme='GitHub';ShowIcons=$true;UseSingleInstance=$false;CheckForUpdatesOnStartup=$false}|ConvertTo-Json|Set-Content -LiteralPath (Join-Path $profile 'settings.json') -Encoding UTF8
$env:NDR_RESOURCE_DIR=Join-Path $root 'Resources'
$env:NDR_ALLOCATION_AUDIT='1'
$env:NDR_ALLOCATION_AUDIT_CYCLES=[string]$Cycles
$env:NDR_ALLOCATION_AUDIT_PERIOD_MS=[string]$PeriodMs
if($RedrawOnly){$env:NDR_ALLOCATION_AUDIT_REDRAW_ONLY='1'}else{Remove-Item Env:NDR_ALLOCATION_AUDIT_REDRAW_ONLY -ErrorAction SilentlyContinue}
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class NdrAllocationQa {
 public delegate bool EnumProc(IntPtr h, IntPtr p);
 [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc proc,IntPtr p);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint pid);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr GetWindow(IntPtr h,uint command);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h,uint msg,IntPtr w,IntPtr l);
 public static IntPtr VisibleWindow(uint pid) {
    IntPtr result=IntPtr.Zero;
    EnumWindows(delegate(IntPtr h,IntPtr p){
       uint found; GetWindowThreadProcessId(h,out found);
       if(found!=pid || !IsWindowVisible(h)) return true;
       result=h; return false;
    },IntPtr.Zero);
    return result;
 }
}
'@
function Wait-For($check,[string]$message,[int]$seconds=20) {
    $until=[DateTime]::UtcNow.AddSeconds($seconds)
    do {
        $r=& $check
        if($r){return $r}
        Start-Sleep -Milliseconds 50
    } while([DateTime]::UtcNow -lt $until)
    throw $message
}
function Owned-Children {
    @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($app.Id)"|Where-Object {$_.ExecutablePath -ieq $Exe -and $_.CommandLine -match '--ndr-fluent-settings-child'})
}
$app=$null
try{
    $app=Start-Process -FilePath $Exe -ArgumentList @('--profile',('"'+$profile+'"'),'--left',('"'+$left+'"'),'--right',('"'+$right+'"'),'--language','en') -PassThru
    $owner=Wait-For {$app.Refresh();if($app.MainWindowHandle -ne [IntPtr]::Zero){$app.MainWindowHandle}} 'No isolated owner'
    $audit=Join-Path $profile 'allocation-audit.jsonl'
    for($round=1;$round -le $Cycles;$round++){
        if(-not $RedrawOnly){
        $window=Wait-For {
            foreach($child in (Owned-Children)){
                $h=[NdrAllocationQa]::VisibleWindow([uint32]$child.ProcessId)
                if($h -eq [IntPtr]::Zero){continue}
                $realOwner=[NdrAllocationQa]::GetWindow($h,4)
                [uint32]$parentPid=0
                $null=[NdrAllocationQa]::GetWindowThreadProcessId($realOwner,[ref]$parentPid)
                if($parentPid -eq $app.Id -and -not [NdrAllocationQa]::IsWindowEnabled($realOwner)){
                    return [pscustomobject]@{Id=[int]$child.ProcessId;Handle=$h;Owner=$realOwner}
                }
            }
        } "No owned native renderer at round $round"
        $owner=$window.Owner
        [uint32]$found=0
        $null=[NdrAllocationQa]::GetWindowThreadProcessId($window.Handle,[ref]$found)
        if($found -ne $window.Id){throw 'Window ownership changed'}
        if(-not [NdrAllocationQa]::PostMessage($window.Handle,0x10,[IntPtr]::Zero,[IntPtr]::Zero)){throw "Cannot close owned renderer at round $round"}
        $null=Wait-For {[NdrAllocationQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 0} "Renderer not retired at round $round" 10
        }else{
            if(@(Owned-Children).Count){throw 'Redraw control unexpectedly spawned preferences'}
        }
        $null=Wait-For {
            if(Test-Path -LiteralPath $audit){
                @(Get-Content -LiteralPath $audit|Where-Object {$_ -match '"phase":"after-close"'}).Count -ge $round
            }
        } "Missing close sample $round" ([math]::Max(5,[math]::Ceiling($PeriodMs/1000)+3))
        if($round%10 -eq 0 -or $round -eq $Cycles){$mode=if($RedrawOnly){'Redraw control'}else{'Direct native open/close'};Write-Host "$mode PASS: $round/$Cycles"}
    }
    $rows=@(Get-Content -LiteralPath $audit|ForEach-Object {$_|ConvertFrom-Json}|Where-Object {$_.phase -eq 'after-close'})
    if($rows.Count -ne $Cycles -or @($rows|Where-Object {-not $_.memory_valid}).Count){throw 'Incomplete allocation samples'}
    $warmup=[math]::Min(20,$Cycles)
    $a=$rows[$warmup-1];$b=$rows[-1]
    $remaining=@(Owned-Children).Count
    if($remaining -ne 0){throw 'Owned renderer remained after final sample'}
    $retirementAvailable=$null -ne $b.PSObject.Properties['graceful']
    if($retirementAvailable){
        $expectedRetirements=if($RedrawOnly){0}else{$Cycles}
        if($b.retireFailed -ne 0 -or ($b.graceful+$b.forced) -ne $expectedRetirements){throw 'Unexpected renderer retirement counts'}
    }
    $measured=$Cycles -gt $warmup
    $delta=if($measured){($b.private-$a.private)/1MB}else{$null}
    $nativeDelta=$null
    if($env:NDR_ALLOCATION_AUDIT_NATIVE -eq '1'){
        if(@($rows|Where-Object {$null -eq $_.native}).Count){throw 'Missing native memory samples'}
        if($measured){
            $nativeDelta=[ordered]@{}
            foreach($key in @('heapAllocated','heapCommitted','heapReserved','primaryAllocated','primaryCommitted','virtualPrivate','privateRegions','mapped','image','heaps','validHeaps','privateReadWrite','privateGuard','privateExecutable','privateNoAccess','privateOther','private2MiBRegions','private4MiBRegions')){
                if($null -eq $a.native.PSObject.Properties[$key] -or $null -eq $b.native.PSObject.Properties[$key]){continue}
                $nativeDelta[$key]=[long]$b.native.$key-[long]$a.native.$key
            }
        }
    }
    # Passing the functional cycle test is independent of the memory budget.
    # Short runs and redraw controls are not settings-memory acceptance tests.
    $targetMet=if($measured -and -not $RedrawOnly -and $Cycles -ge 100){$delta -le 3}else{$null}
    if((Get-FileHash -LiteralPath $Exe).Hash -ne $sourceHash){throw 'Isolated candidate changed during audit'}
    $report=[ordered]@{status='PASS';periodMs=$PeriodMs;cycles=$Cycles;noUia=$true;redrawOnly=$RedrawOnly.IsPresent;warmup=$warmup;measuredCycles=$Cycles-$warmup;liveBytesDelta=if($measured){$b.live-$a.live}else{$null};blocksDelta=if($measured){$b.blocks-$a.blocks}else{$null};privateMiBDelta=$delta;memoryTargetMiB=3;memoryTargetMet=$targetMet;nativeDelta=$nativeDelta;graceful=$b.graceful;forced=$b.forced;retireFailed=$b.retireFailed;remainingRenderers=$remaining;candidateSha256=(Get-FileHash $Exe).Hash;profile=$profile}
    $report|ConvertTo-Json -Depth 5|Set-Content -LiteralPath (Join-Path $qa 'report.json') -Encoding UTF8
    $report|ConvertTo-Json -Depth 5
} finally{
    if($app){
        foreach($child in (Owned-Children)){
            $h=[NdrAllocationQa]::VisibleWindow([uint32]$child.ProcessId)
            if($h -ne [IntPtr]::Zero){$null=[NdrAllocationQa]::PostMessage($h,0x10,[IntPtr]::Zero,[IntPtr]::Zero)}
        }
        Start-Sleep -Milliseconds 300
        foreach($child in (Owned-Children)){Stop-Process -Id $child.ProcessId -ErrorAction SilentlyContinue}
        $app.Refresh()
        if(-not $app.HasExited -and $app.Path -ieq $Exe){
            $null=$app.CloseMainWindow()
            if(-not $app.WaitForExit(3000)){Stop-Process -Id $app.Id}
        }
    }
}
