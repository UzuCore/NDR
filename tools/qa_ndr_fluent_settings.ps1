# Historical native-child QA for pre-migration executables only. Use qa_ndr_allocation_audit.ps1 for in-process paint/cancel testing.
# Exercise the real preferences from a real NDR executable, using an isolated profile.
# No Viewer, mock application, installed executable, or live user profile is used.
param([string]$Exe = '', [string]$Language = 'en', [string]$Theme = 'GitHub', [switch]$CheckLayout, [ValidateRange(0,1000)][int]$RepeatOpen = 0, [switch]$CheckLocalizedTabs, [switch]$ReleaseAutomationRefs, [switch]$CheckEscape, [ValidateSet('All','Initial','Checkbox','Text','Dropdown')][string]$EscapeCase='All')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Exe) { $Exe = Join-Path $root 'target\release\ndr.exe' }
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$candidateHash=(Get-FileHash -LiteralPath $Exe).Hash
if ($Exe -ieq 'D:\NDR\ndr.exe' -or $Exe -ieq 'D:\NDRworks\release\ndr.exe') { throw 'Use a separate verified build for QA.' }
$qa = Join-Path $root ('target\fluent-qa\' + [guid]::NewGuid().ToString('N'))
$profile = Join-Path $qa 'profile'
$left = Join-Path $qa 'left'
$right = Join-Path $qa 'right'
New-Item -ItemType Directory -Path $profile,$left,$right -Force | Out-Null
$settings = Join-Path $profile 'settings.json'
@{Language=$Language; Theme=$Theme; ShowIcons=$true; UseSingleInstance=$false; CheckForUpdatesOnStartup=$false; EscapeKeyAction=0} | ConvertTo-Json | Set-Content -LiteralPath $settings -Encoding UTF8
$env:NDR_RESOURCE_DIR = Join-Path $root 'Resources'
# Direct single-case mode uses a feature-gated audit build to open the
# actual native child without relying on desktop foreground or menu UIA.
if($EscapeCase -ne 'All'){
    if(-not $CheckEscape){throw 'Direct EscapeCase requires CheckEscape'}
    $env:NDR_ALLOCATION_AUDIT='1'
    $env:NDR_ALLOCATION_AUDIT_CYCLES='1'
    Remove-Item Env:NDR_ALLOCATION_AUDIT_REDRAW_ONLY -ErrorAction SilentlyContinue
}
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes,System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class NdrFluentQa {
 [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowProc callback, IntPtr param);
 public delegate bool EnumWindowProc(IntPtr h, IntPtr param);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, uint attribute, out uint value, uint size);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint m, IntPtr w, IntPtr l, uint flags, uint timeout, out IntPtr result);
 [DllImport("user32.dll")] public static extern bool DrawIconEx(IntPtr dc, int x, int y, IntPtr icon, int w, int ht, uint frame, IntPtr brush, uint flags);
 [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out Rect rect);
 [StructLayout(LayoutKind.Sequential)] public struct MonitorInfo { public uint Size; public Rect Monitor,Work; public uint Flags; }
 [DllImport("user32.dll")] public static extern IntPtr MonitorFromWindow(IntPtr h, uint flags);
 [DllImport("user32.dll",EntryPoint="GetMonitorInfoW")] public static extern bool GetMonitorInfo(IntPtr h, ref MonitorInfo info);
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after,int x,int y,int w,int ht,uint flags);
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h,int cmd);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder text, int count);
 public static IntPtr FindVisibleWindow(uint process) {
   IntPtr found = IntPtr.Zero;
   EnumWindows(delegate(IntPtr h, IntPtr unused) {
     uint pid; GetWindowThreadProcessId(h, out pid);
     if(pid != process || !IsWindowVisible(h)) return true;
     var title = new System.Text.StringBuilder(512);
     if(GetWindowText(h,title,title.Capacity) == 0) return true;
     found = h; return false;
   }, IntPtr.Zero);
   return found;
 }
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
 [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr h);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [StructLayout(LayoutKind.Sequential)] public struct Point { public int X,Y; }
 [DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref Point p);
}
'@
function Wait-For([scriptblock]$Check, [string]$Message, [int]$Seconds = 20) {
    $end = [DateTime]::UtcNow.AddSeconds($Seconds)
    do {
        $r = & $Check
        if ($r) { return $r }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $end)
    throw $Message
}
function Owned-Children {
    @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($app.Id)" | Where-Object {
        $_.ExecutablePath -ieq $Exe -and $_.CommandLine -match '--ndr-fluent-settings-child'
    })
}
function Find-Window([int]$ProcessId) {
    $hwnd = [NdrFluentQa]::FindVisibleWindow([uint32]$ProcessId)
    if ($hwnd -ne [IntPtr]::Zero) { return [Windows.Automation.AutomationElement]::FromHandle($hwnd) }
}
function Find-Control($window,[string]$Name,[string]$Type) {
    $elements = $window.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
    foreach ($e in $elements) {
        if ($e.Current.ControlType.ProgrammaticName -eq ('ControlType.'+$Type) -and $e.Current.Name -match $Name) { return $e }
    }
    return $null
}
function Invoke-Control($e) { $e.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke() }
function Send-OwnedEscape($window) {
    $h=[IntPtr]$window.Current.NativeWindowHandle
    [uint32]$pidForWindow=0
    $null=[NdrFluentQa]::GetWindowThreadProcessId($h,[ref]$pidForWindow)
    if(-not @(Owned-Children|Where-Object {$_.ProcessId -eq $pidForWindow}).Count){throw 'Refusing Escape outside isolated preferences'}
    if(-not [NdrFluentQa]::PostMessage($h,0x100,[IntPtr]27,[IntPtr]65537)){throw 'Escape keydown failed'}
    if(-not [NdrFluentQa]::PostMessage($h,0x101,[IntPtr]27,[IntPtr]3221291009)){throw 'Escape keyup failed'}
}
function Assert-EscapeRetired($window,[string]$label) {
    Send-OwnedEscape $window
    $null=Wait-For {[NdrFluentQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 0} ("Escape did not retire "+$label) 10
    $app.Refresh()
    if($app.HasExited -or [NdrFluentQa]::IsIconic($owner)){throw "Escape closed or minimized the main window: $label"}
    Write-Host "Escape PASS: $label"
}
function Get-WorkArea([IntPtr]$h) {
    $m=New-Object 'NdrFluentQa+MonitorInfo';$m.Size=[Runtime.InteropServices.Marshal]::SizeOf($m)
    if(-not [NdrFluentQa]::GetMonitorInfo([NdrFluentQa]::MonitorFromWindow($h,2),[ref]$m)){throw 'Monitor work area unavailable'}
    $m.Work
}
function Get-CaptionColors([IntPtr]$h) {
    [uint32]$background=0; [uint32]$foreground=0
    $bgResult=[NdrFluentQa]::DwmGetWindowAttribute($h,35,[ref]$background,4)
    $fgResult=[NdrFluentQa]::DwmGetWindowAttribute($h,36,[ref]$foreground,4)
    if($bgResult -eq 0 -and $fgResult -eq 0){return @($background,$foreground)}
    # Explicit caption colors are set-only on some Windows builds.
    # Fall back to inspecting the actual rendered title bar below.
    return $null
}
function Get-IconHash([IntPtr]$h,[string]$name) {
    $icon=[IntPtr]::Zero
    if([NdrFluentQa]::SendMessageTimeout($h,0x007F,[IntPtr]0,[IntPtr]0,2,1000,[ref]$icon) -eq [IntPtr]::Zero -or $icon -eq [IntPtr]::Zero){throw 'Small window icon missing'}
    $bitmap=New-Object Drawing.Bitmap(32,32)
    $graphics=[Drawing.Graphics]::FromImage($bitmap)
    $memory=New-Object IO.MemoryStream
    $sha=[Security.Cryptography.SHA256]::Create()
    try {
        $graphics.Clear([Drawing.Color]::Black)
        $dc=$graphics.GetHdc()
        try{$ok=[NdrFluentQa]::DrawIconEx($dc,0,0,$icon,32,32,0,[IntPtr]::Zero,3)}finally{$graphics.ReleaseHdc($dc)}
        if(-not $ok){throw 'Window icon could not be rendered'}
        $bitmap.Save((Join-Path $qa ($name+'-icon.png')),[Drawing.Imaging.ImageFormat]::Png)
        # GDI does not define destination alpha for all icon formats. Compare
        # the rendered RGB pixels instead of PNG encoder/alpha metadata.
        $pixels=New-Object byte[] (32*32*3)
        for($y=0;$y -lt 32;$y++){for($x=0;$x -lt 32;$x++){
            $p=$bitmap.GetPixel($x,$y);$i=($y*32+$x)*3
            $pixels[$i]=$p.R;$pixels[$i+1]=$p.G;$pixels[$i+2]=$p.B
        }}
        [BitConverter]::ToString($sha.ComputeHash($pixels)).Replace('-','')
    } finally {$sha.Dispose();$memory.Dispose();$graphics.Dispose();$bitmap.Dispose()}
}
function Assert-CaptionTheme($window) {
    $h=[IntPtr]$window.Current.NativeWindowHandle
    $expected=@(switch($Theme){
        'GitHub' {0x2D2621;0xF3EDE6}
        'Nexus' {0x2E2C2B;0xC8C6C5}
        'Classic' {0xEDEBEB;0x202020}
        default {throw 'Unrecognized QA skin'}
    })
    $main=Get-CaptionColors $owner
    $dialog=Get-CaptionColors $h
    if($main -and ($main[0] -ne $expected[0] -or $main[1] -ne $expected[1])){throw "Owner caption differs from expected skin: $main"}
    if($dialog -and ($dialog[0] -ne $expected[0] -or $dialog[1] -ne $expected[1])){throw "Dialog caption differs from expected skin: $dialog"}
    Capture-Preferences $window 'caption-theme'
    $bitmap=New-Object Drawing.Bitmap((Join-Path $qa 'caption-theme.png'))
    try {
        # A clear span of the native title bar, away from the text/icon/buttons.
        $sample=$bitmap.GetPixel([int]($bitmap.Width/2),20)
        $rgb=([uint32]$sample.R -bor ([uint32]$sample.G -shl 8) -bor ([uint32]$sample.B -shl 16))
        Write-Host ('Rendered caption: RGB '+$sample.R+','+$sample.G+','+$sample.B)
        if($rgb -ne $expected[0]){throw "Rendered title bar differs from skin: $rgb, expected $($expected[0])"}
    } finally {$bitmap.Dispose()}
    $ownerIcon=Get-IconHash $owner 'main'
    $dialogIcon=Get-IconHash $h 'settings'
    if($ownerIcon -ne $dialogIcon){throw 'Dialog small icon differs from main window icon'}
    Write-Host ('Caption PASS: '+$Theme+' rendered skin background, same icon')
}
function Assert-Centered($window) {
    $p=New-Object 'NdrFluentQa+Rect'; $c=New-Object 'NdrFluentQa+Rect'
    if(-not [NdrFluentQa]::GetWindowRect($owner,[ref]$p) -or -not [NdrFluentQa]::GetWindowRect([IntPtr]$window.Current.NativeWindowHandle,[ref]$c)){throw 'Cannot read owner/dialog geometry'}
    $work=Get-WorkArea $owner
    $width=$c.Right-$c.Left; $height=$c.Bottom-$c.Top
    $x=[math]::Max($work.Left,[math]::Min($work.Right-$width,($p.Left+$p.Right-$width)/2))
    $y=[math]::Max($work.Top,[math]::Min($work.Bottom-$height,($p.Top+$p.Bottom-$height)/2))
    $dx=[math]::Abs($c.Left-$x);$dy=[math]::Abs($c.Top-$y)
    if($dx -gt 8 -or $dy -gt 8){throw "Settings not centered: expected ($x,$y), actual ($($c.Left),$($c.Top)); delta ($dx,$dy)"}
    Write-Host "Center PASS: dx=$dx dy=$dy"
}
function Click-QaPoint($window,[double]$x,[double]$y) {
    $h=[IntPtr]$window.Current.NativeWindowHandle
    [uint32]$pidForWindow=0
    $null=[NdrFluentQa]::GetWindowThreadProcessId($h,[ref]$pidForWindow)
    if(-not @(Owned-Children|Where-Object {$_.ProcessId -eq $pidForWindow}).Count){throw 'Refusing click outside isolated preferences'}
    $b=$window.Current.BoundingRectangle
    if($x -lt $b.Left -or $x -ge $b.Right -or $y -lt $b.Top -or $y -ge $b.Bottom){throw 'QA click outside preferences'}
    $p=New-Object 'NdrFluentQa+Point';$p.X=[int]$x;$p.Y=[int]$y
    $null=[NdrFluentQa]::ScreenToClient($h,[ref]$p)
    $l=[IntPtr](([int64]($p.X -band 0xffff)) -bor (([int64]($p.Y -band 0xffff)) -shl 16))
    $null=[NdrFluentQa]::PostMessage($h,0x0200,[IntPtr]::Zero,$l)
    $null=[NdrFluentQa]::PostMessage($h,0x0201,[IntPtr]1,$l)
    Start-Sleep -Milliseconds 50
    $null=[NdrFluentQa]::PostMessage($h,0x0202,[IntPtr]::Zero,$l)
    Start-Sleep -Milliseconds 120
}
function Test-FormatPicker($window,[string]$name,[string]$custom,[string[]]$presets,[switch]$KeepLast) {
    $f=Wait-For {Find-Control $window ('^'+[regex]::Escape($name)+'$') 'Edit'} ('Missing format edit: '+$name)
    $v=$f.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
    $original=$v.Current.Value
    $v.SetValue($custom)
    $null=Wait-For {$v.Current.Value -ceq $custom} ('Custom format did not update: '+$name) 5
    $arrow=Wait-For {Find-Control $window ('^'+[regex]::Escape($name+' '+[char]0x25BE)+'$') 'Button'} ('Missing format chevron: '+$name)
    $a=$arrow.Current.BoundingRectangle
    if($a.Width -lt 24 -or $a.Height -lt 22){throw 'Format chevron clipped or too small'}
    $indices=if($KeepLast){@(1,5)}else{@(5,1)}
    foreach($i in $indices) {
        Click-QaPoint $window ($a.Left+$a.Width/2) ($a.Top+$a.Height/2)
        if($i -eq 5){Capture-Preferences $window ($name+'-popup')}
        $option=Wait-For {Find-Control $window ('^'+[regex]::Escape($presets[$i])+'$') 'Button'} ('Preset not visible: '+$presets[$i]) 4
        $r=$option.Current.BoundingRectangle
        if($r.Width -lt 150 -or $r.Height -lt 20 -or $option.Current.IsOffscreen){throw 'Format option is clipped'}
        Click-QaPoint $window ($r.Left+$r.Width/2) ($r.Top+$r.Height/2)
        $null=Wait-For {$v.Current.Value -ceq $presets[$i]} ('Preset not reflected in edit buffer: '+$presets[$i]) 5
    }
    if(-not $KeepLast){
        $v.SetValue($original)
        $null=Wait-For {$v.Current.Value -ceq $original} ('Restore format failed: '+$name) 5
    }
    Write-Host "Format PASS: $name"
}
function Show-CapsuleField($window,[string]$name) {
    $pattern='^'+[regex]::Escape($name)+'$'
    $bounds=$window.Current.BoundingRectangle
    $hwnd=[IntPtr]$window.Current.NativeWindowHandle
    [uint32]$pidForWindow=0
    $null=[NdrFluentQa]::GetWindowThreadProcessId($hwnd,[ref]$pidForWindow)
    if(-not @(Owned-Children|Where-Object {$_.ProcessId -eq $pidForWindow}).Count){throw 'Refusing scroll outside isolated QA preferences'}
    $x=[int]($bounds.Left+$bounds.Width*0.75)
    $y=[int]($bounds.Top+$bounds.Height*0.55)
    $point=[IntPtr](([int64]($x -band 0xffff)) -bor (([int64]($y -band 0xffff)) -shl 16))
    $client=New-Object 'NdrFluentQa+Point'; $client.X=$x; $client.Y=$y
    $null=[NdrFluentQa]::ScreenToClient($hwnd,[ref]$client)
    $clientPoint=[IntPtr](([int64]($client.X -band 0xffff)) -bor (([int64]($client.Y -band 0xffff)) -shl 16))
    for($attempt=0;$attempt -lt 35;$attempt++){
        $field=Find-Control $window $pattern 'Edit'
        if($field){
            $r=$field.Current.BoundingRectangle
            if(-not $field.Current.IsOffscreen -and $r.Top -ge $bounds.Top+85 -and $r.Bottom -le $bounds.Bottom-65){return $field}
            $delta=if($r.Top -lt $bounds.Top+85){120}else{-120}
        } else {$delta=-240}
        $wheel=[IntPtr](([int64]($delta -band 0xffff)) -shl 16)
        $null=[NdrFluentQa]::PostMessage($hwnd,0x0200,[IntPtr]::Zero,$clientPoint)
        $null=[NdrFluentQa]::PostMessage($hwnd,0x020A,$wheel,$point)
        Start-Sleep -Milliseconds 140
    }
    Capture-Preferences $window 'capsule-scroll-failure'
    $window.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.Edit'}|ForEach-Object {Write-Host ($_.Current.Name+' '+$_.Current.BoundingRectangle.ToString()+' off='+$_.Current.IsOffscreen)}
    throw "Unable to reveal capsule field: $name"
}
function Test-Capsule($window,[string]$name,[int]$minimum,[int]$maximum,[string]$suffix='') {
    $field=Wait-For {Find-Control $window ('^'+[regex]::Escape($name)+'$') 'Edit'} ('Missing capsule field: '+$name)
    $value=$field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
    $original=[int]$value.Current.Value
    $r=$field.Current.BoundingRectangle
    $all=$window.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
    $steps=@($all|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' -and ($_.Current.Name -eq '+' -or $_.Current.Name -eq [string][char]0x2212)})
    $plus=$steps|Where-Object {$_.Current.Name -eq '+' -and [math]::Abs($_.Current.BoundingRectangle.Y-$r.Y) -lt 5 -and $_.Current.BoundingRectangle.X -ge $r.Right - 3}|Sort-Object {$_.Current.BoundingRectangle.X}|Select-Object -First 1
    $minus=$steps|Where-Object {$_.Current.Name -eq [string][char]0x2212 -and [math]::Abs($_.Current.BoundingRectangle.Y-$r.Y) -lt 5 -and $_.Current.BoundingRectangle.Right -le $r.Left + 3}|Sort-Object {$_.Current.BoundingRectangle.X} -Descending|Select-Object -First 1
    if(-not $plus -or -not $minus){throw "Capsule buttons missing for $name"}
    if($suffix) {
        $unit=@($all|Where-Object {$_.Current.Name -ceq $suffix -and -not $_.Current.IsOffscreen -and $_.Current.BoundingRectangle.Left -ge $r.Right-2 -and $_.Current.BoundingRectangle.Right -le $plus.Current.BoundingRectangle.Left+1 -and [math]::Abs($_.Current.BoundingRectangle.Y-$r.Y) -lt 5})
        if($unit.Count -ne 1){throw "Expected one $suffix suffix in $name capsule"}
        $u=$unit[0].Current.BoundingRectangle
        if($u.Left -lt $r.Right-2 -or $u.Left-$r.Right -gt 7 -or $u.Right -gt $plus.Current.BoundingRectangle.Left+1 -or [math]::Abs($u.Y-$r.Y) -gt 4){throw 'Unit must sit beside the numeric value inside the capsule'}
    } elseif($plus.Current.BoundingRectangle.X-$r.Right -gt 6 -or $r.Left-$minus.Current.BoundingRectangle.Right -gt 6){throw "Capsule segments separated: $name"}
    Assert-CapsuleSeams $window $name $minus.Current.BoundingRectangle $plus.Current.BoundingRectangle
    $value.SetValue([string]$maximum)
    $null=Wait-For {[int]$value.Current.Value -eq $maximum -and -not $plus.Current.IsEnabled} ('Direct input or upper bound failed: '+$name) 5
    Invoke-Control $minus
    try { $null=Wait-For {[int]$value.Current.Value -eq $maximum-1} ('Decrement failed: '+$name) 5 } catch {
        Capture-Preferences $window 'capsule-decrement-failure'
        $fresh=Find-Control $window ('^'+[regex]::Escape($name)+'$') 'Edit'
        Write-Host ('Current='+$value.Current.Value+'; fresh='+$fresh.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value+'; minus-enabled='+$minus.Current.IsEnabled)
        throw
    }
    $value.SetValue([string]$minimum)
    $null=Wait-For {[int]$value.Current.Value -eq $minimum -and -not $minus.Current.IsEnabled} ('Direct input or lower bound failed: '+$name) 5
    Invoke-Control $plus
    $null=Wait-For {[int]$value.Current.Value -eq $minimum+1} ('Increment failed: '+$name) 5
    $value.SetValue([string]$original)
    $null=Wait-For {[int]$value.Current.Value -eq $original} ('Restore failed: '+$name) 5
    Write-Host "Capsule PASS: $name"
}
function Capture-Preferences($window,[string]$name) {
    # Capture only the tested window, never the user's desktop.
    $h=[IntPtr]$window.Current.NativeWindowHandle
    $rect=New-Object 'NdrFluentQa+Rect'
    if (-not [NdrFluentQa]::GetWindowRect($h,[ref]$rect)) { return }
    $width=$rect.Right-$rect.Left; $height=$rect.Bottom-$rect.Top
    if ($width -lt 1 -or $height -lt 1 -or $width -gt 4096 -or $height -gt 4096) { return }
    $bitmap=New-Object Drawing.Bitmap($width,$height)
    $graphics=[Drawing.Graphics]::FromImage($bitmap)
    try {
        $dc=$graphics.GetHdc()
        try { $ok=[NdrFluentQa]::PrintWindow($h,$dc,2) } finally { $graphics.ReleaseHdc($dc) }
        if($ok){$bitmap.Save((Join-Path $qa ($name+'.png')),[Drawing.Imaging.ImageFormat]::Png)}
    } finally { $graphics.Dispose(); $bitmap.Dispose() }
}
function Assert-CapsuleSeams($window,[string]$name,$minus,$plus) {
    # Verify the actual rendered divider columns, including their ends.
    $shot='seams-'+($name -replace '[^a-zA-Z0-9-]','-')
    Start-Sleep -Milliseconds 100
    Capture-Preferences $window $shot
    $wr=New-Object 'NdrFluentQa+Rect'
    if(-not [NdrFluentQa]::GetWindowRect([IntPtr]$window.Current.NativeWindowHandle,[ref]$wr)){throw 'Seam window geometry missing'}
    $bitmap=New-Object Drawing.Bitmap((Join-Path $qa ($shot+'.png')))
    try {
        $top=[int][math]::Round($minus.Top-$wr.Top)
        $bottom=[int][math]::Round($minus.Bottom-$wr.Top)
        $mid=[int][math]::Floor(($top+$bottom)/2)
        $expected=@([int][math]::Round($minus.Right-$wr.Left),[int]([math]::Round($plus.Left-$wr.Left)-1))
        $length=$bottom-$top
        foreach($center in $expected){
            $best=0
            foreach($x in ($center-2)..($center+2)){
                if($x-3 -lt 0 -or $x+3 -ge $bitmap.Width -or $top -lt 0 -or $bottom -gt $bitmap.Height){continue}
                $color=$bitmap.GetPixel($x,$mid).ToArgb()
                if($color -eq $bitmap.GetPixel($x-3,$mid).ToArgb() -or $color -eq $bitmap.GetPixel($x+3,$mid).ToArgb()){continue}
                $run=0
                for($y=$top;$y -lt $bottom;$y++){
                    if($bitmap.GetPixel($x,$y).ToArgb() -eq $color){$run++}else{break}
                }
                if($run -gt $best){$best=$run}
            }
            if($best -ne $length){throw "Divider interrupted for $name at x=$center ($best/$length pixels)"}
        }
        Write-Host "Seam PASS: $name (both $length/$length pixels)"
    } finally {$bitmap.Dispose()}
}
function Open-Preferences {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $issued = [Diagnostics.Stopwatch]::new()
    if($EscapeCase -ne 'All'){
        $issued.Restart()
    } elseif(Test-Path -LiteralPath (Join-Path $root ('Resources\Languages\'+$Language+'.lang'))) {
        $toolsPattern='^Tools$'; $optionsPattern='^(O\.\s*)?(Options|Settings|Preferences)(\.{3})?(\s.*)?$'
        if($Language -ne 'en'){
            $catalog=Get-Content -LiteralPath (Join-Path $root ('Resources\Languages\'+$Language+'.lang')) -Encoding UTF8
            $toolsText=((($catalog|Where-Object {$_ -like 'ToolButton.tbTools=*'}|Select-Object -First 1) -split '=',2)[1] -replace '\(&.\)','' -replace '&','').Trim()
            $optionText=((($catalog|Where-Object {$_ -like 'Menu.miOptions=*'}|Select-Object -First 1) -split '=',2)[1] -replace '^&?O\.\s*','')
            if(-not $toolsText -or -not $optionText){throw 'Localized Tools/Settings caption missing'}
            $toolsPattern='^'+[regex]::Escape($toolsText); $optionsPattern='^(O\.\s*)?'+[regex]::Escape($optionText)+'(\s.*)?$'
        }
        $tools = Wait-For {
            $app.Refresh()
            $main = [Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
            Find-Control $main $toolsPattern 'Button'
        } 'Tools menu not accessible'
        $null=[NdrFluentQa]::SetForegroundWindow($app.MainWindowHandle)
        Invoke-Control $tools
        Start-Sleep -Milliseconds 500
        try {
            $options = Wait-For {
                $main = [Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle)
                Find-Control $main $optionsPattern 'Button'
            } 'Options menu not accessible' 4
            $issued.Restart()
            Invoke-Control $options
        } catch {
            # Use the documented shortcut only if our isolated QA window
            # actually owns the foreground. Never send input to another app.
            $shell = New-Object -ComObject WScript.Shell
            if (-not $shell.AppActivate($app.Id)) { throw }
            $null = Wait-For {
                [uint32]$foregroundPid=0
                $null=[NdrFluentQa]::GetWindowThreadProcessId([NdrFluentQa]::GetForegroundWindow(),[ref]$foregroundPid)
                $foregroundPid -eq $app.Id
            } 'QA NDR is not foreground; refusing shortcut fallback' 5
            $issued.Restart()
            $shell.SendKeys('^{F12}')
        }
    } else {
        $shell = New-Object -ComObject WScript.Shell
        if (-not $shell.AppActivate($app.Id)) { throw 'Unable to activate the QA NDR window' }
        $null = Wait-For {
            [uint32]$foregroundPid=0
            $null=[NdrFluentQa]::GetWindowThreadProcessId([NdrFluentQa]::GetForegroundWindow(),[ref]$foregroundPid)
            $foregroundPid -eq $app.Id
        } 'QA NDR is not foreground; refusing to send keyboard input' 5
        $issued.Restart()
        $shell.SendKeys('^{F12}')
    }
    $window = Wait-For {
        foreach ($child in (Owned-Children)) {
            $w = Find-Window $child.ProcessId
            if ($w -and $w.Current.Name -and -not $w.Current.IsOffscreen) { return $w }
        }
    } 'Native Slint preferences did not open from Ctrl+F12'
    [PSCustomObject]@{Window=$window; OpenMs=$clock.Elapsed.TotalMilliseconds; CommandMs=$issued.Elapsed.TotalMilliseconds}
}
$app = $null
try {
    $app = Start-Process -FilePath $Exe -ArgumentList @('--profile',('"'+$profile+'"'),'--left',('"'+$left+'"'),'--right',('"'+$right+'"'),'--language',$Language) -PassThru
    $owner = Wait-For { $app.Refresh(); if ($app.MainWindowHandle -ne [IntPtr]::Zero) { $app.MainWindowHandle } } 'NDR main window did not open'
    Start-Sleep -Seconds 3
    $app.Refresh()
    $owner = $app.MainWindowHandle
    if($CheckLayout){
        $work=Get-WorkArea $owner
        $ww=[int][math]::Min(1100,$work.Right-$work.Left-20);$wh=[int][math]::Min(800,$work.Bottom-$work.Top-20)
        $null=[NdrFluentQa]::ShowWindow($owner,9)
        $x=if($Theme -eq 'Nexus'){$work.Right-$ww-10}else{$work.Left+10}
        $y=if($Theme -eq 'Classic'){$work.Bottom-$wh-10}else{$work.Top+10}
        $null=[NdrFluentQa]::SetWindowPos($owner,[IntPtr]::Zero,$x,$y,$ww,$wh,0x14)
        Start-Sleep -Milliseconds 350
    }
    $first = Open-Preferences
    $w = $first.Window
    if ([NdrFluentQa]::IsWindowEnabled($owner)) { throw 'Preferences did not disable the owner' }
    Assert-Centered $w
    Assert-CaptionTheme $w
    Capture-Preferences $w 'first-frame'
    $childProcess = Get-Process -Id $w.Current.ProcessId
    $cpuBefore = $childProcess.TotalProcessorTime.TotalMilliseconds
    $memory = $childProcess.WorkingSet64
    Start-Sleep -Milliseconds 2000
    $childProcess.Refresh()
    $idleCpu = ($childProcess.TotalProcessorTime.TotalMilliseconds-$cpuBefore)/2000*100
    Capture-Preferences $w 'settled-frame'
    $focusChecked=$false
    $pathButtons=0
    $stepperButtons=0
    $capsuleFields=0
    $immediateSave=$null
    $savedAfterClose=$null
    $formatFields=0
    $repeatStats=$null
    $localizedTabs=0
    $escapeChecks=0
    if ($CheckEscape) {
        if($Language -ne 'en'){throw 'Escape control labels currently require English QA'}
        if($EscapeCase -ne 'All'){
            switch($EscapeCase){
                'Initial' { Assert-EscapeRetired $w 'initial focus'; $escapeChecks++ }
                'Checkbox' {
                    $icon=Wait-For {Find-Control $w '^Show (file )?Icon(s)?$' 'CheckBox'} 'Show Icon missing'
                    $toggle=$icon.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
                    $toggle.Toggle()
                    $null=Wait-For {$toggle.Current.ToggleState -eq [Windows.Automation.ToggleState]::Off} 'Draft checkbox did not change'
                    Assert-EscapeRetired $w 'edited checkbox'; $escapeChecks++
                    if((Get-Content -LiteralPath $settings -Raw|ConvertFrom-Json).ShowIcons -ne $true){throw 'Escape saved draft checkbox'}
                }
                'Text' {
                    $field=Wait-For {Find-Control $w '^Date format$' 'Edit'} 'Date format field missing'
                    $v=$field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
                    $original=$v.Current.Value
                    $r=$field.Current.BoundingRectangle
                    Click-QaPoint $w ($r.Left+$r.Width/2) ($r.Top+$r.Height/2)
                    $v.SetValue('dd.MM.yyyy')
                    $null=Wait-For {$v.Current.Value -ceq 'dd.MM.yyyy'} 'Text draft was not edited'
                    Assert-EscapeRetired $w 'focused text input'; $escapeChecks++
                    $saved=Get-Content -LiteralPath $settings -Raw|ConvertFrom-Json
                    if($saved.DateFormat -and $saved.DateFormat -cne $original){throw 'Escape persisted edited format'}
                }
                'Dropdown' {
                    $arrow=Wait-For {Find-Control $w ('^Date format '+[char]0x25BE+'$') 'Button'} 'Date format arrow missing'
                    $bounds=$arrow.Current.BoundingRectangle
                    Click-QaPoint $w ($bounds.Left+$bounds.Width/2) ($bounds.Top+$bounds.Height/2)
                    $null=Wait-For {Find-Control $w '^dd-MMM-yyyy$' 'Button'} 'Date format popup did not open' 5
                    Send-OwnedEscape $w
                    $null=Wait-For {try{(-not (Find-Control $w '^dd-MMM-yyyy$' 'Button')) -and -not [NdrFluentQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 1}catch{$false}} 'Escape did not close only the dropdown' 5
                    Write-Host 'Escape PASS: dropdown closes first'; $escapeChecks++
                    Assert-EscapeRetired $w 'after dropdown'; $escapeChecks++
                }
            }
        } else {
        Assert-EscapeRetired $w 'initial focus'
        $escapeChecks++
        $w=(Open-Preferences).Window
        $icon=Wait-For {Find-Control $w '^Show (file )?Icon(s)?$' 'CheckBox'} 'Show Icon missing'
        $toggle=$icon.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
        $toggle.Toggle()
        $null=Wait-For {$toggle.Current.ToggleState -eq [Windows.Automation.ToggleState]::Off} 'Draft checkbox did not change'
        Assert-EscapeRetired $w 'edited checkbox'
        $escapeChecks++
        $w=(Open-Preferences).Window
        $icon=Wait-For {Find-Control $w '^Show (file )?Icon(s)?$' 'CheckBox'} 'Show Icon missing after Escape'
        if($icon.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -ne [Windows.Automation.ToggleState]::On){throw 'Escape saved an uncommitted draft'}
        $field=Wait-For {Find-Control $w '^Date format$' 'Edit'} 'Date format field missing'
        $value=$field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
        $original=$value.Current.Value
        $arrow=Wait-For {Find-Control $w ('^Date format '+[char]0x25BE+'$') 'Button'} 'Date format arrow missing'
        $bounds=$arrow.Current.BoundingRectangle
        Click-QaPoint $w ($bounds.Left+$bounds.Width/2) ($bounds.Top+$bounds.Height/2)
        $null=Wait-For {Find-Control $w '^dd-MMM-yyyy$' 'Button'} 'Date format popup did not open' 5
        Send-OwnedEscape $w
        $null=Wait-For {try{(-not (Find-Control $w '^dd-MMM-yyyy$' 'Button')) -and -not [NdrFluentQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 1}catch{$false}} 'Escape did not close only the dropdown' 5
        $escapeChecks++
        Write-Host 'Escape PASS: dropdown closes first'
        $field=Wait-For {Find-Control $w '^Date format$' 'Edit'} 'Date format field missing after dropdown'
        $r=$field.Current.BoundingRectangle
        Click-QaPoint $w ($r.Left+$r.Width/2) ($r.Top+$r.Height/2)
        $field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue('dd.MM.yyyy')
        Assert-EscapeRetired $w 'focused text input'
        $escapeChecks++
        $w=(Open-Preferences).Window
        $field=Wait-For {Find-Control $w '^Date format$' 'Edit'} 'Date format field missing after cancel'
        if($field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value -cne $original){throw 'Escape persisted edited format'}
        Assert-EscapeRetired $w 'reopen unchanged'
        $escapeChecks++
        }
    } elseif ($RepeatOpen -gt 0) {
        # Close only the verified owned renderer; never reuse/kill another app.
        $latencies=@()
        $app.Refresh(); $beforePrivate=$app.PrivateMemorySize64
        $samples=@()
        $warmupRound=[math]::Min(20,$RepeatOpen)
        $opened=$first
        for($round=1;$round -le $RepeatOpen;$round++){
            if($round -gt 1){$opened=Open-Preferences}
            $window=$opened.Window
            if([NdrFluentQa]::IsWindowEnabled($owner)){throw 'Owner enabled while settings visible'}
            $latencies+=([double]$opened.CommandMs)
            $childId=$window.Current.ProcessId
            if(-not @(Owned-Children|Where-Object {$_.ProcessId -eq $childId}).Count){throw 'Renderer ownership mismatch'}
            $null=[NdrFluentQa]::PostMessage([IntPtr]$window.Current.NativeWindowHandle,0x10,[IntPtr]::Zero,[IntPtr]::Zero)
            $null=Wait-For {[NdrFluentQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 0} ('Renderer did not retire at round '+$round) 10
            if($ReleaseAutomationRefs){
                $window=$null; $opened=$null; $first.Window=$null; $w=$null
                [GC]::Collect(); [GC]::WaitForPendingFinalizers(); [GC]::Collect()
            }
            if($round % 10 -eq 0 -or $round -eq $RepeatOpen -or $round -eq $warmupRound){
                $app.Refresh()
                $samples+=[pscustomobject]@{round=$round;privateBytes=$app.PrivateMemorySize64;workingSetBytes=$app.WorkingSet64;threads=$app.Threads.Count;handles=$app.HandleCount}
                Write-Host "Open/close PASS: $round/$RepeatOpen"
            }
        }
        $app.Refresh(); $sorted=@($latencies|Sort-Object)
        $warm=$samples|Where-Object {$_.round -eq $warmupRound}|Select-Object -First 1
        $last=$samples[-1]
        $repeatStats=[ordered]@{cycles=$RepeatOpen; medianCommandMs=$sorted[[int][math]::Floor(($sorted.Count-1)/2)]; p95CommandMs=$sorted[[int][math]::Floor(($sorted.Count-1)*0.95)]; maxCommandMs=$sorted[-1]; ownerPrivateDeltaMiB=($app.PrivateMemorySize64-$beforePrivate)/1MB; warmupCycles=$warmupRound; ownerWarmPrivateDeltaMiB=($last.privateBytes-$warm.privateBytes)/1MB; ownerWarmThreadDelta=$last.threads-$warm.threads; ownerWarmHandleDelta=$last.handles-$warm.handles; samples=$samples; remainingRenderers=@(Owned-Children).Count}
    } elseif ($CheckLocalizedTabs) {
        $catalog=Get-Content -LiteralPath (Join-Path $root ('Resources\Languages\'+$Language+'.lang')) -Encoding UTF8
        $entries=@{}; $section=''
        foreach($line in $catalog){
            if($line -match '^\s*\[([^\]]+)\]\s*$'){$section=$Matches[1];continue}
            if($line -match '^([^=]+)=(.*)$'){$entries[$section+'.'+$Matches[1].Trim()]=$Matches[2]}
        }
        $keys=@('tsDisplay','tsTree','tsColor','tsOption','tsExtProgram','tsPath','tsFunctionKey','tsEtc')|ForEach-Object {'formPreferences.TabSheet.'+$_}
        $keys+=@('NDR.UI_SETTINGS_LABORATORY')
        foreach($key in $keys){
            if(-not $entries.ContainsKey($key)){throw "Missing localized tab: $key"}
            $name=($entries[$key] -replace '&&',([string][char]0xE000) -replace '&','' -replace ([string][char]0xE000),'&')
            $tab=Wait-For {Find-Control $w ('^'+[regex]::Escape($name)+'$') 'Button'} ('Missing localized UI tab: '+$name) 5
            Invoke-Control $tab; Start-Sleep -Milliseconds 180
            Capture-Preferences $w ('localized-tab-'+$localizedTabs)
            $localizedTabs++
        }
        Write-Host "Localized tabs PASS: $Language $localizedTabs/9"
    } elseif ($Language -eq 'en') {
        if ($CheckLayout) {
            $tabNames = @('File lists','Folder tree','Colors','Behavior','External apps','Locations','Function keys','Other','Laboratory')
            $tabRects = @()
            foreach ($name in $tabNames) {
                $e = Wait-For { Find-Control $w ('^'+[regex]::Escape($name)+'$') 'Button' } ('Missing top tab: '+$name)
                $tabRects += $e.Current.BoundingRectangle
            }
            $top = $tabRects[0].Y
            if (@($tabRects | Where-Object {[math]::Abs($_.Y-$top) -gt 3}).Count -gt 0) { throw 'Tabs are not on the same horizontal row' }
            for ($i=1;$i -lt $tabRects.Count;$i++){if ($tabRects[$i].X -le $tabRects[$i-1].X) { throw 'Tab order not preserved' }}
            foreach ($name in $tabNames[1..8]) {
                $e = Find-Control $w ('^'+[regex]::Escape($name)+'$') 'Button'
                Invoke-Control $e
                Start-Sleep -Milliseconds 350
                Capture-Preferences $w ($name -replace ' ','-')
                if ($name -eq 'Locations') {
                    $list=$w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
                    $browse=@($list|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' -and $_.Current.Name -match '^Browse'})
                    $pathButtons=$browse.Count
                    if($pathButtons -ne 7){throw "Expected seven path browse buttons; got $pathButtons"}
                    $win=$w.Current.BoundingRectangle
                    foreach($b in $browse){$r=$b.Current.BoundingRectangle; if($r.Width -lt 80 -or $r.Height -lt 25 -or $r.Right -gt $win.Right - 5 -or $r.Left -lt $win.Left -or $b.Current.IsOffscreen){throw 'Browse button is clipped or too small'}}
                    $browse|ForEach-Object {@{name=$_.Current.Name; x=$_.Current.BoundingRectangle.X; y=$_.Current.BoundingRectangle.Y; width=$_.Current.BoundingRectangle.Width;height=$_.Current.BoundingRectangle.Height}}|ConvertTo-Json|Set-Content -LiteralPath (Join-Path $qa 'browse-bounds.json') -Encoding UTF8
                }
                if ($name -eq 'Colors') {
                    $list = $w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
                    if (@($list | Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.ListItem'}).Count -lt 10) { throw 'Original color list is not displayed' }
                }
                if ($name -eq 'Function keys') {
                    $list = $w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
                    if (@($list | Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.ListItem'}).Count -lt 12) { throw 'Original function key list is not displayed' }
                }
                if ($name -eq 'Other') {
                    $null=Wait-For { Find-Control $w '.*' 'Slider' } 'Transparency slider missing'
                    Test-Capsule $w 'Recent folder limit' 0 10
                    $capsuleFields++
                }
                if ($name -eq 'Folder tree') {
                    Test-Capsule $w 'Tree item width' 60 400 'px'
                    $capsuleFields++
                }
                if ($name -eq 'Laboratory') {
                    $labFields=@(
                        @('Left folder tree width',50,600,'px'),
                        @('Right folder tree width',50,600,'px'),
                        @(('Session duration (1'+[char]0x2013+'1440)'),1,1440,'min')
                    )
                    foreach($field in $labFields){
                        $null=Show-CapsuleField $w $field[0]
                        Test-Capsule $w $field[0] $field[1] $field[2] $field[3]
                        Capture-Preferences $w ('Laboratory-capsule-'+$capsuleFields)
                        $capsuleFields++
                    }
                }
            }
            Invoke-Control (Find-Control $w '^File lists$' 'Button')
            Start-Sleep -Milliseconds 350
            Capture-Preferences $w 'File-lists'
            $list=$w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
            $steps=@($list|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' -and ($_.Current.Name -eq '+' -or $_.Current.Name -eq [string][char]0x2212)})
            $stepperButtons=$steps.Count
            if($stepperButtons -ne 4){throw "Expected four horizontal stepper buttons; got $stepperButtons"}
            $radios=@($list|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.RadioButton'})
            if($radios.Count -lt 3){throw 'Character case radio buttons missing'}
            # Exercise the first numeric field using its geometrically adjacent
            # buttons, not a synthetic direct edit of the settings file.
            $rowSpacing=Wait-For {Find-Control $w '^Spacing between rows$' 'Edit'} 'Row spacing input not accessible'
            $valuePattern=$rowSpacing.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
            $originalValue=[int]$valuePattern.Current.Value
            $r=$rowSpacing.Current.BoundingRectangle
            $plus=$steps|Where-Object {$_.Current.Name -eq '+' -and [math]::Abs($_.Current.BoundingRectangle.Y-$r.Y) -lt 5 -and $_.Current.BoundingRectangle.X -ge $r.Right - 3}|Sort-Object {$_.Current.BoundingRectangle.X}|Select-Object -First 1
            $minus=$steps|Where-Object {$_.Current.Name -eq [string][char]0x2212 -and [math]::Abs($_.Current.BoundingRectangle.Y-$r.Y) -lt 5 -and $_.Current.BoundingRectangle.Right -le $r.Left + 3}|Sort-Object {$_.Current.BoundingRectangle.X} -Descending|Select-Object -First 1
            if(-not $plus -or -not $minus){throw 'Spacing stepper buttons not aligned with field'}
            if($originalValue -lt 10){Invoke-Control $plus; $null=Wait-For {[int]$valuePattern.Current.Value -eq $originalValue+1} 'Plus did not increment'; Invoke-Control $minus}
            else{Invoke-Control $minus; $null=Wait-For {[int]$valuePattern.Current.Value -eq $originalValue-1} 'Minus did not decrement'; Invoke-Control $plus}
            $null=Wait-For {[int]$valuePattern.Current.Value -eq $originalValue} 'Stepper did not return to original value'
            Test-Capsule $w 'Spacing between rows' 0 10 'px'
            Test-Capsule $w 'Thumbnail size' 64 300 'px'
            $capsuleFields+=2
            Test-FormatPicker $w 'Date format' 'dd.MM.yyyy' @('yyyy/MM/dd','yyyy-MM-dd','M/d/yyyy','MM/dd/yyyy','dd-MMM-yyyy','MMM dd, yy')
            Test-FormatPicker $w 'Time format' 'HH.mm.ss' @('HH:mm','H:mm','hh:mm tt','h:mm tt','HH:mm:ss','H:mm:ss')
            $formatFields=2
            $left = $w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
            $layout = @($left | Where-Object {$_.Current.Name -and -not $_.Current.IsOffscreen} | ForEach-Object { @{name=$_.Current.Name;type=$_.Current.ControlType.ProgrammaticName;x=$_.Current.BoundingRectangle.X;y=$_.Current.BoundingRectangle.Y;width=$_.Current.BoundingRectangle.Width;height=$_.Current.BoundingRectangle.Height} })
            $layout | ConvertTo-Json -Depth 3 | Set-Content -LiteralPath (Join-Path $qa 'layout.json') -Encoding UTF8
        }
        $icon = Wait-For { Find-Control $w '^Show (file )?Icon(s)?$' 'CheckBox' } 'Show Icon is not accessible'
        $toggle = $icon.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
        $initial = $toggle.Current.ToggleState
        $toggle.Toggle()
        $null = Wait-For { $toggle.Current.ToggleState -ne $initial } 'Checkbox did not change'
        $cancel = Wait-For { Find-Control $w '^Cancel$' 'Button' } 'Cancel is not accessible'
        $childHwnd=[IntPtr]$w.Current.NativeWindowHandle
        if([NdrFluentQa]::GetForegroundWindow() -ne $childHwnd){$null=[NdrFluentQa]::SetForegroundWindow($childHwnd); Start-Sleep -Milliseconds 150}
        $focusChecked=[NdrFluentQa]::GetForegroundWindow() -eq $childHwnd
        Invoke-Control $cancel
        $null = Wait-For { [NdrFluentQa]::IsWindowEnabled($owner) -and @(Owned-Children).Count -eq 0 } 'Cancel did not restore owner and retire the child'
        if($focusChecked){$null=Wait-For {[NdrFluentQa]::GetForegroundWindow() -eq $owner} 'Cancel failed to restore main window foreground' 5}
        $reopen = Open-Preferences
        $w = $reopen.Window
        Assert-Centered $w
    Assert-CaptionTheme $w
        $icon = Wait-For { Find-Control $w '^Show (file )?Icon(s)?$' 'CheckBox' } 'Show Icon missing after reopen'
        $toggle = $icon.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
        if ($toggle.Current.ToggleState -ne $initial) { throw 'Cancel persisted an edited value' }
        $toggle.Toggle()
        $null = Wait-For { $toggle.Current.ToggleState -ne $initial } 'Checkbox did not change after reopen'
        if($CheckLayout){
            $spacing=Wait-For {Find-Control $w '^Spacing between rows$' 'Edit'} 'Numeric apply field missing'
            $spacing.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue('3')
            Test-FormatPicker $w 'Date format' 'dd.MM.yyyy' @('yyyy/MM/dd','yyyy-MM-dd','M/d/yyyy','MM/dd/yyyy','dd-MMM-yyyy','MMM dd, yy') -KeepLast
            Test-FormatPicker $w 'Time format' 'HH.mm.ss' @('HH:mm','H:mm','hh:mm tt','h:mm tt','HH:mm:ss','H:mm:ss') -KeepLast
        }
        Start-Sleep -Milliseconds 150
        $apply = Wait-For { Find-Control $w '^Apply$' 'Button' } 'Apply is not accessible'
        Invoke-Control $apply
        $w=Wait-For {
            if([NdrFluentQa]::IsWindowEnabled($owner)){return}
            foreach($child in (Owned-Children)){
                $window=Find-Window $child.ProcessId
                if($window -and -not $window.Current.IsOffscreen){
                    $control=Find-Control $window '^Show (file )?Icon(s)?$' 'CheckBox'
                    if($control -and $control.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -ne $initial){return $window}
                }
            }
        } 'Apply did not restore preferences with the edited value'
        Assert-Centered $w
    Assert-CaptionTheme $w
        $checkDisk={try{$v=Get-Content -LiteralPath $settings -Raw|ConvertFrom-Json; ($v.ShowIcons -eq $false) -and (-not $CheckLayout -or ($v.ListLineSpace -eq 3 -and $v.DateFormat -ceq 'MMM dd, yy' -and $v.TimeFormat -ceq 'H:mm:ss'))}catch{$false}}
        try{$null=Wait-For $checkDisk 'Immediate save delayed' 5;$immediateSave=$true}catch{$immediateSave=$false;Write-Host 'Immediate save delayed; verifying normal-close persistence'}
        Invoke-Control (Wait-For {Find-Control $w '^Cancel$' 'Button'} 'Cancel missing after Apply')
        $null=Wait-For {[NdrFluentQa]::IsWindowEnabled($owner)} 'Owner not enabled after closing applied settings'
        $app.Refresh()
        if($app.Path -ine $Exe){throw 'QA owner path mismatch'}
        $null=$app.CloseMainWindow()
        if(-not $app.WaitForExit(8000)){throw 'QA owner failed to close normally'}
        $null=Wait-For $checkDisk 'Applied settings not persisted after normal close' 5
        $savedAfterClose=$true
    }
    elseif($Language -eq 'ko' -and $CheckLayout){
        $catalog=Get-Content -LiteralPath (Join-Path $root 'Resources\Languages\ko.lang') -Encoding UTF8
        function Get-CatalogCaption($key){(($catalog|Where-Object {$_ -like ($key+'=*')}|Select-Object -First 1) -split '=',2)[1]}
        Test-FormatPicker $w (Get-CatalogCaption 'Caption.lDateFormat') 'dd.MM.yyyy' @('yyyy/MM/dd','yyyy-MM-dd','M/d/yyyy','MM/dd/yyyy','dd-MMM-yyyy','MMM dd, yy')
        Test-FormatPicker $w (Get-CatalogCaption 'Caption.lTimeFormat') 'HH.mm.ss' @('HH:mm','H:mm','hh:mm tt','h:mm tt','HH:mm:ss','H:mm:ss')
        $formatFields=2
        $pathTab=Wait-For {Find-Control $w ('^'+[regex]::Escape((Get-CatalogCaption 'TabSheet.tsPath'))+'$') 'Button'} 'Korean path tab missing'
        Invoke-Control $pathTab; Start-Sleep -Milliseconds 250; Capture-Preferences $w 'Locations'
        $lab=Wait-For {Find-Control $w ('^'+[regex]::Escape((Get-CatalogCaption 'UI_SETTINGS_LABORATORY'))+'$') 'Button'} 'Korean Laboratory tab missing'
        $list=$w.FindAll([Windows.Automation.TreeScope]::Descendants,[Windows.Automation.Condition]::TrueCondition)
        $browse=@($list|Where-Object {$_.Current.ControlType.ProgrammaticName -eq 'ControlType.Button' -and $_.Current.Name -eq (Get-CatalogCaption 'UI_SETTINGS_BROWSE_FOLDER')})
        $pathButtons=$browse.Count
        if($pathButtons -ne 7){throw "Expected seven Korean browse buttons, got $pathButtons"}
        $win=$w.Current.BoundingRectangle
        foreach($b in $browse){$r=$b.Current.BoundingRectangle;if($r.Width -lt 80 -or $r.Height -lt 25 -or $r.Right -gt $win.Right - 5 -or $b.Current.IsOffscreen){throw 'Korean browse button is clipped'}}
        Invoke-Control $lab; Start-Sleep -Milliseconds 250; Capture-Preferences $w 'Laboratory'
    }
    if((Get-FileHash -LiteralPath $Exe).Hash -ne $candidateHash){throw 'Candidate changed during native preferences QA'}
    $report = [ordered]@{status='PASS'; language=$Language; theme=$Theme; profile=$profile; candidateSha256=(Get-FileHash -LiteralPath $Exe).Hash; openMs=$first.OpenMs; commandOpenMs=$first.CommandMs; rendererWorkingSetMiB=$memory/1MB; idleCpuSingleCorePct=$idleCpu; checkedApplyCancel=($Language -eq 'en' -and $RepeatOpen -eq 0 -and -not $CheckLocalizedTabs -and -not $CheckEscape);escapeChecks=$escapeChecks;escapeCase=$EscapeCase; immediateSave=$immediateSave; savedAfterClose=$savedAfterClose; checkedOriginalLayout=($CheckLayout.IsPresent -and $Language -eq 'en' -and $RepeatOpen -eq 0 -and -not $CheckLocalizedTabs); checkedForegroundRestore=$focusChecked; browseButtons=$pathButtons; stepperButtons=$stepperButtons; capsuleFields=$capsuleFields; formatFields=$formatFields; centered=$true;captionMatchesOwner=$true;iconMatchesOwner=$true;repeat=$repeatStats;localizedTabs=$localizedTabs}
    $report | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $qa 'report.json') -Encoding UTF8
    $report | ConvertTo-Json
} finally {
    if ($app) {
        foreach ($child in (Owned-Children)) {
            $w = Find-Window $child.ProcessId
            if ($w) { $null = [NdrFluentQa]::PostMessage([IntPtr]$w.Current.NativeWindowHandle,0x10,[IntPtr]::Zero,[IntPtr]::Zero) }
        }
        Start-Sleep -Milliseconds 300
        foreach ($child in (Owned-Children)) { Stop-Process -Id $child.ProcessId -ErrorAction SilentlyContinue }
        $app.Refresh()
        if (-not $app.HasExited -and $app.Path -ieq $Exe) {
            $null = $app.CloseMainWindow()
            if (-not $app.WaitForExit(3000)) { Stop-Process -Id $app.Id }
        }
    }
}
