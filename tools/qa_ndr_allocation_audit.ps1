# Run an allocation-audit feature build in an isolated profile. No UIA or global keyboard/mouse input.
param([Parameter(Mandatory=$true)][string]$Exe,[ValidateRange(1,1000)][int]$Cycles=100,[switch]$RedrawOnly,[ValidateRange(250,10000)][int]$PeriodMs=750,[switch]$CaptureRegions,[switch]$IdleOnly,[switch]$RendererProbe,[switch]$GlFinish,[switch]$MinimalRenderer,[switch]$LegacyChild,[switch]$KeyboardCancel,[switch]$InjectedEscape)
$ErrorActionPreference='Stop'
if($InjectedEscape -and ($KeyboardCancel -or $LegacyChild -or $IdleOnly -or $RedrawOnly)){throw "InjectedEscape is only for in-process settings cycles"}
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
$env:NDR_ALLOCATION_AUDIT_ACK='1'
if($GlFinish -and -not $RendererProbe){throw 'GlFinish requires RendererProbe'}
if($MinimalRenderer -and (-not $RedrawOnly -or -not $RendererProbe -or $IdleOnly)){throw 'MinimalRenderer requires RedrawOnly and RendererProbe'}
if($MinimalRenderer){$env:NDR_ALLOCATION_AUDIT_MINIMAL='1'}else{Remove-Item Env:NDR_ALLOCATION_AUDIT_MINIMAL -ErrorAction SilentlyContinue}
if($RendererProbe){$env:NDR_ALLOCATION_AUDIT_RENDERER='1'}else{Remove-Item Env:NDR_ALLOCATION_AUDIT_RENDERER -ErrorAction SilentlyContinue}
if($GlFinish){$env:NDR_ALLOCATION_AUDIT_GL_FINISH='1'}else{Remove-Item Env:NDR_ALLOCATION_AUDIT_GL_FINISH -ErrorAction SilentlyContinue}
if($IdleOnly -and $RedrawOnly){throw 'Select one control mode'}
$env:NDR_ALLOCATION_AUDIT_CYCLES=if($IdleOnly){'0'}else{[string]$Cycles}
$env:NDR_ALLOCATION_AUDIT_PERIOD_MS=[string]$PeriodMs
if($RedrawOnly){$env:NDR_ALLOCATION_AUDIT_REDRAW_ONLY='1'}else{Remove-Item Env:NDR_ALLOCATION_AUDIT_REDRAW_ONLY -ErrorAction SilentlyContinue}
Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Collections.Generic;
public static class NdrAllocationQa {
 // Only virtual allocation metadata of the explicitly launched QA
 // process is inspected. No ReadProcessMemory or memory contents.
 [StructLayout(LayoutKind.Sequential)]
 struct MBI {
    public IntPtr BaseAddress, AllocationBase;
    public uint AllocationProtect;
    public UIntPtr RegionSize;
    public uint State, Protect, Type;
 }
 [DllImport("kernel32.dll",SetLastError=true)] static extern UIntPtr VirtualQueryEx(IntPtr h,IntPtr address,out MBI data,UIntPtr size);
 public sealed class Region {
    public ulong Base, Reserved, Committed, Guard, ReadWrite;
 }
 public static Region[] Regions(IntPtr process) {
    var groups=new Dictionary<ulong,Region>();
    ulong address=0;
    // x64 QA executable, stop at the first inaccessible address.
    if(IntPtr.Size!=8) throw new InvalidOperationException("x64 PowerShell required");
    for(int i=0;i<100000;i++){
       MBI m;
       if(VirtualQueryEx(process,new IntPtr((long)address),out m,(UIntPtr)Marshal.SizeOf(typeof(MBI))).ToUInt64()==0){
          if(address==0 || Marshal.GetLastWin32Error()!=87) throw new InvalidOperationException("VirtualQueryEx failed");
          var result=new List<Region>(groups.Values);result.Sort((a,b)=>a.Base.CompareTo(b.Base));return result.ToArray();
       }
       ulong len=m.RegionSize.ToUInt64(), start=(ulong)m.BaseAddress.ToInt64(), next=start+len;
       if(len==0||next<=address)throw new InvalidOperationException("Invalid region progression");
       if(m.Type==0x20000 && (m.State==0x1000||m.State==0x2000)){
          ulong key=(ulong)m.AllocationBase.ToInt64();Region g;
          if(!groups.TryGetValue(key,out g)){g=new Region{Base=key};groups.Add(key,g);}
          g.Reserved+=len;
          if(m.State==0x1000){g.Committed+=len;if((m.Protect&0x100)!=0)g.Guard+=len;else if((m.Protect&0xff)==4)g.ReadWrite+=len;}
       }
       address=next;
    }
    throw new InvalidOperationException("Region walk exceeded bound");
 }
 public delegate bool EnumProc(IntPtr h, IntPtr p);
 [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc proc,IntPtr p);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h,out uint pid);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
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
    @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($app.Id)"|Where-Object {$_.ExecutablePath -ieq $Exe -and (-not $LegacyChild -or $_.CommandLine -match '--ndr-fluent-settings-child')})
}
function Compare-Regions($before,$after){
    $old=@{};$new=@{}
    foreach($g in $before){$old[[string]$g.Base]=$g}
    foreach($g in $after){$new[[string]$g.Base]=$g}
    [long]$created=0;[long]$released=0;[long]$retained=0
    $newCount=0;$releasedCount=0;$changes=@()
    foreach($g in $after){
        $prior=$old[[string]$g.Base]
        if($null -eq $prior){$created+=[long]$g.Committed;$newCount++;$delta=[long]$g.Committed;$kind='new'}
        else{$delta=[long]$g.Committed-[long]$prior.Committed;$retained+=$delta;$kind='retained-address'}
        if($delta -ne 0){$changes+= [pscustomobject]@{kind=$kind;reserved=[long]$g.Reserved;before=if($prior){[long]$prior.Committed}else{0};after=[long]$g.Committed;delta=$delta;guard=[long]$g.Guard;readWrite=[long]$g.ReadWrite}}
    }
    foreach($g in $before){if(-not $new.ContainsKey([string]$g.Base)){$released+=[long]$g.Committed;$releasedCount++}}
    # Do not persist raw allocation base addresses. Same address is not
    # proof that a reservation was never freed/reused between samples.
    [ordered]@{beforeGroups=$before.Count;afterGroups=$after.Count;newGroups=$newCount;releasedGroups=$releasedCount;newCommitted=$created;releasedCommitted=$released;retainedDelta=$retained;netCommitted=($created-$released+$retained);largestPositive=@($changes|Where-Object delta -gt 0|Sort-Object delta -Descending|Select-Object -First 12)}
}
$app=$null
try{
    $app=Start-Process -FilePath $Exe -ArgumentList @('--profile',('"'+$profile+'"'),'--left',('"'+$left+'"'),'--right',('"'+$right+'"'),'--language','en') -PassThru
    $owner=Wait-For {$app.Refresh();if($app.MainWindowHandle -ne [IntPtr]::Zero){$app.MainWindowHandle}} 'No isolated owner'
    $audit=Join-Path $profile 'allocation-audit.jsonl'
    $warmup=[math]::Min(20,$Cycles)
    $regionStart=$null;$regionEnd=$null
    $idleRows=@()
    if($IdleOnly){Start-Sleep -Seconds 3}
    for($round=1;$round -le $Cycles;$round++){
        if($IdleOnly){
            $app.Refresh()
            if($app.HasExited){throw 'Idle QA process exited'}
            if(@(Owned-Children).Count){throw 'Idle control unexpectedly spawned preferences'}
            $idleRows+= [pscustomobject]@{private=$app.PrivateMemorySize64;memory_valid=$true;phase='after-close';graceful=0;forced=0;retireFailed=0}
            if($CaptureRegions -and ($round -eq $warmup -or $round -eq $Cycles)){
                $snap=@([NdrAllocationQa]::Regions($app.Handle))
                if($round -eq $warmup){$regionStart=$snap}
                if($round -eq $Cycles){$regionEnd=$snap}
            }
            if($round%10 -eq 0 -or $round -eq $Cycles){Write-Host "Idle control PASS: $round/$Cycles"}
            if($round -lt $Cycles){Start-Sleep -Milliseconds $PeriodMs}
            continue
        }
        if(-not $RedrawOnly -and $LegacyChild){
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
        }elseif(-not $RedrawOnly){
            $paint=Join-Path $profile 'allocation-settings-paint.jsonl'
            $null=Wait-For { if(Test-Path -LiteralPath $paint){ @(Get-Content -LiteralPath $paint).Count -ge $round } } "No visible settings paint $round"
            $app.Refresh()
            if($app.HasExited -or @(Owned-Children).Count -or -not [NdrAllocationQa]::IsWindowEnabled($owner)){throw "Unexpected settings process or disabled owner at $round"}
            if($KeyboardCancel){
                [uint32]$ownerPid=0
                $null=[NdrAllocationQa]::GetWindowThreadProcessId($owner,[ref]$ownerPid)
                if($ownerPid -ne $app.Id){throw 'Owner identity changed'}
                if(-not [NdrAllocationQa]::PostMessage($owner,0x100,[IntPtr]0x1b,[IntPtr]0x00010001)){throw 'Cannot post owned Escape down'}
                if(-not [NdrAllocationQa]::PostMessage($owner,0x101,[IntPtr]0x1b,[IntPtr](-1073676287))){throw 'Cannot post owned Escape up'}
            }elseif($InjectedEscape){
                [IO.File]::WriteAllText((Join-Path $profile 'allocation-settings-escape'),[string]$round)
            }else{
                [IO.File]::WriteAllText((Join-Path $profile 'allocation-settings-cancel'),[string]$round)
            }
        }else{
            if(@(Owned-Children).Count){throw 'Redraw control unexpectedly spawned preferences'}
        }
        $null=Wait-For {
            if(Test-Path -LiteralPath $audit){
                @(Get-Content -LiteralPath $audit|Where-Object {$_ -match '"phase":"after-close"'}).Count -ge $round
            }
        } "Missing close sample $round" ([math]::Max(5,[math]::Ceiling($PeriodMs/1000)+3))
        if($CaptureRegions -and ($round -eq $warmup -or $round -eq $Cycles)){
            $app.Refresh()
            if($app.HasExited){throw 'QA process exited during region capture'}
            $snap=@([NdrAllocationQa]::Regions($app.Handle))
            if($round -eq $warmup){$regionStart=$snap}
            if($round -eq $Cycles){$regionEnd=$snap}
        }
        $app.Refresh()
        if($app.HasExited -or [NdrAllocationQa]::IsIconic($owner)){throw "Owner closed/minimized at round $round"}
        # Allow the next cycle only after observing the preceding result.
        [IO.File]::WriteAllText((Join-Path $profile 'allocation-audit-ack'),[string]$round)
        if($round%10 -eq 0 -or $round -eq $Cycles){$mode=if($RedrawOnly){'Redraw control'}elseif($LegacyChild){'Direct native open/close'}else{'In-process paint/cancel'};Write-Host "$mode PASS: $round/$Cycles"}
    }
    $rows=if($IdleOnly){@($idleRows)}else{@(Get-Content -LiteralPath $audit|ForEach-Object {$_|ConvertFrom-Json}|Where-Object {$_.phase -eq 'after-close'})}
    if(-not $IdleOnly -and (Get-Content -LiteralPath (Join-Path $profile 'allocation-audit-ack') -Raw) -ne [string]$Cycles){throw 'Missing cycle acknowledgment'}
    if($rows.Count -ne $Cycles -or @($rows|Where-Object {-not $_.memory_valid}).Count){throw 'Incomplete allocation samples'}
    $a=$rows[$warmup-1];$b=$rows[-1]
    if($InjectedEscape -and $b.injectedEscapes -ne $Cycles){throw "Wrong injected Escape count"}
    $remaining=@(Owned-Children).Count
    if($remaining -ne 0){throw 'Owned renderer remained after final sample'}
    $retirementAvailable=$null -ne $b.PSObject.Properties['graceful']
    if($retirementAvailable){
        $expectedRetirements=if($LegacyChild -and -not $RedrawOnly -and -not $IdleOnly){$Cycles}else{0}
        if($b.retireFailed -ne 0 -or ($b.graceful+$b.forced) -ne $expectedRetirements){throw 'Unexpected renderer retirement counts'}
    }
    $measured=$Cycles -gt $warmup
    $delta=if($measured){($b.private-$a.private)/1MB}else{$null}
    $nativeDelta=$null
    if(-not $IdleOnly -and $env:NDR_ALLOCATION_AUDIT_NATIVE -eq '1'){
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
    $targetMet=if($measured -and -not $RedrawOnly -and -not $IdleOnly -and -not $GlFinish -and $Cycles -ge 100){$delta -le 3}else{$null}
    if((Get-FileHash -LiteralPath $Exe).Hash -ne $sourceHash){throw 'Isolated candidate changed during audit'}
    $regionDelta=if($CaptureRegions -and $measured){Compare-Regions $regionStart $regionEnd}else{$null}
    if($IdleOnly){$idleRows|ConvertTo-Json -Depth 3|Set-Content -LiteralPath (Join-Path $qa 'idle-samples.json') -Encoding UTF8}
    $renderer=$null;$paintedDelta=$null;$finishDelta=$null
    if($MinimalRenderer -and (Get-Content -LiteralPath (Join-Path $profile 'allocation-minimal-marker') -Raw) -ne 'minimal-glow-control'){throw 'Minimal renderer was not entered'}
    if($RendererProbe){
        $renderer=Get-Content -LiteralPath (Join-Path $profile 'allocation-renderer.json') -Raw|ConvertFrom-Json
        if($renderer.finish -ne $GlFinish.IsPresent){throw 'Wrong renderer control mode'}
        if($measured -and -not $IdleOnly){
            $paintedDelta=[long]$b.paintedFrames-[long]$a.paintedFrames
            $finishDelta=[long]$b.glFinished-[long]$a.glFinished
            if($paintedDelta -le 0 -or ($GlFinish -and $finishDelta -ne $paintedDelta) -or (-not $GlFinish -and $finishDelta -ne 0)){throw 'Renderer intervention not observed'}
        }
    }
    $paintSummary=$null
    if(-not $LegacyChild -and -not $IdleOnly -and -not $RedrawOnly){
        $paintRows=@(Get-Content -LiteralPath (Join-Path $profile 'allocation-settings-paint.jsonl')|ForEach-Object {$_|ConvertFrom-Json})
        if($paintRows.Count -ne $Cycles){throw 'Wrong paint count'}
        for($i=0;$i -lt $Cycles;$i++){if($paintRows[$i].cycle -ne ($i+1) -or $paintRows[$i].paintMs -lt 0){throw 'Invalid paint row'}}
        $sorted=@($paintRows|Select-Object -ExpandProperty paintMs|Sort-Object)
        $paintSummary=[ordered]@{firstMs=$paintRows[0].paintMs;medianMs=$sorted[[int][Math]::Floor(($Cycles-1)*0.5)];p95Ms=$sorted[[int][Math]::Max(0,[Math]::Ceiling($Cycles*0.95)-1)];maxMs=$sorted[-1];method='first visible Glow callback, not DWM present';closeMethod=if($KeyboardCancel){'targeted WM_KEYDOWN/WM_KEYUP Escape'}elseif($InjectedEscape){'isolated RawInput Escape injection, not physical keyboard'}else{'isolated Cancel control, not keyboard'}}
    }
    $report=[ordered]@{legacyChild=$LegacyChild.IsPresent;settingsPaint=$paintSummary;minimalRenderer=$MinimalRenderer.IsPresent;renderer=$renderer;paintedFramesDelta=$paintedDelta;glFinishedDelta=$finishDelta;status='PASS';periodMs=$PeriodMs;cycles=$Cycles;noUia=$true;redrawOnly=$RedrawOnly.IsPresent;idleOnly=$IdleOnly.IsPresent;regionDelta=$regionDelta;warmup=$warmup;measuredCycles=$Cycles-$warmup;liveBytesDelta=if($measured -and -not $IdleOnly){$b.live-$a.live}else{$null};blocksDelta=if($measured -and -not $IdleOnly){$b.blocks-$a.blocks}else{$null};privateMiBDelta=$delta;memoryTargetMiB=3;memoryTargetMet=$targetMet;nativeDelta=$nativeDelta;graceful=$b.graceful;forced=$b.forced;retireFailed=$b.retireFailed;remainingRenderers=$remaining;candidateSha256=(Get-FileHash $Exe).Hash;profile=$profile}
    $report|ConvertTo-Json -Depth 8|Set-Content -LiteralPath (Join-Path $qa 'report.json') -Encoding UTF8
    $report|ConvertTo-Json -Depth 8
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
