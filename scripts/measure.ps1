<#
.SYNOPSIS
  Measures Ora Tray's RAM and CPU in each README scenario and prints Markdown table rows.

.DESCRIPTION
  Memory and CPU are summed over ora-tray.exe AND every descendant process. WebView2 runs as
  child processes (browser, GPU, renderer, utility), so leaving them out would under-report.
  CPU is the change in total CPU-seconds over a window, from Get-Process.

  Some steps need a human (press the hotkey, click the tray, pick files); the script pauses
  and tells you what to do. Run it in a normal PowerShell window from the repo root:

      powershell -ExecutionPolicy Bypass -File scripts\measure.ps1
      powershell -ExecutionPolicy Bypass -File scripts\measure.ps1 -LongIdleSeconds 300   # adds a 5-min idle row

  Results are printed and saved to measurements.md.

  Build with the embedded UI first. A plain `cargo build --release` loads the dev server
  (localhost:1420) and every window shows "localhost refused to connect":
      cd src-tauri; cargo build --release --features tauri/custom-protocol
#>
param(
  [string]$Exe = ".\src-tauri\target\release\ora-tray.exe",
  [int]$SettleSeconds = 10,
  [int]$CpuWindow = 30,
  [int]$LongIdleSeconds = 0
)

$ErrorActionPreference = "Stop"
$cores = [Environment]::ProcessorCount

function Get-OraProcs {
  # ora-tray.exe plus all descendants.
  $all = @(Get-CimInstance Win32_Process)
  $ids = @(($all | Where-Object Name -eq 'ora-tray.exe').ProcessId)
  do {
    $new = @($all | Where-Object { $ids -contains $_.ParentProcessId -and $ids -notcontains $_.ProcessId })
    $ids += @($new | ForEach-Object ProcessId)
  } while ($new.Count)
  $ids | Where-Object { $_ } | ForEach-Object { Get-Process -Id $_ -ErrorAction SilentlyContinue }
}

function Snap {
  $p = @(Get-OraProcs)
  [pscustomobject]@{
    Procs     = $p.Count
    WorkingMB = [math]::Round((($p | Measure-Object WorkingSet64 -Sum).Sum) / 1MB, 1)
    PrivateMB = [math]::Round((($p | Measure-Object PrivateMemorySize64 -Sum).Sum) / 1MB, 1)
    CpuSec    = [double](($p | Measure-Object CPU -Sum).Sum)
  }
}

$rows = New-Object System.Collections.Generic.List[string]
function Add-Row([string]$name, $snap, [string]$cpu) {
  $line = "| $name | $($snap.Procs) | **$($snap.WorkingMB) MB** | $($snap.PrivateMB) MB | $cpu |"
  $rows.Add($line)
  Write-Host $line -ForegroundColor Green
}

# CPU over a window. Processes that start or exit inside the window are handled by summing per-PID deltas.
function Measure-Cpu([int]$seconds) {
  $before = @{}
  Get-OraProcs | ForEach-Object { $before[$_.Id] = [double]$_.CPU }
  Start-Sleep -Seconds $seconds
  $delta = 0.0
  Get-OraProcs | ForEach-Object {
    $start = 0.0
    if ($before.ContainsKey($_.Id)) { $start = $before[$_.Id] }
    $delta += ([double]$_.CPU - $start)
  }
  $pctOneCore = ($delta / $seconds) * 100
  "{0:N3} CPU-s in {1} s = **{2:N2} %** of one core ({3:N3} % of all {4} cores)" -f $delta, $seconds, $pctOneCore, ($pctOneCore / $cores), $cores
}

# Peak memory while something busy happens (sampled every 250 ms).
function Measure-Peak([int]$seconds) {
  $peak = Snap
  $end = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $end) {
    $s = Snap
    if ($s.WorkingMB -gt $peak.WorkingMB) { $peak = $s }
    Start-Sleep -Milliseconds 250
  }
  $peak
}


Add-Type -Namespace Ora -Name Win -MemberDefinition @"
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern System.IntPtr FindWindow(string cls, string title);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(System.IntPtr h);
"@

function Test-WindowVisible([string]$title) {
  $h = [Ora.Win]::FindWindow([NullString]::Value, $title)  # $null would become "" and match nothing
  ($h -ne [System.IntPtr]::Zero) -and [Ora.Win]::IsWindowVisible($h)
}

# Wait (no keypress needed) until an Ora window is shown / gone. Returns $false on timeout.
function Wait-Window([string]$title, [bool]$visible, [int]$timeoutSec = 120) {
  $end = (Get-Date).AddSeconds($timeoutSec)
  while ((Get-Date) -lt $end) {
    if ((Test-WindowVisible $title) -eq $visible) { return $true }
    Start-Sleep -Milliseconds 200
  }
  Write-Host "    (timed out waiting; this row may not be valid)" -ForegroundColor Red
  $false
}

# Hidden popovers keep their webview for 60 s (windows.rs KEEP_WARM), then free it.
function Wait-Freed([datetime]$since) {
  $left = 75 - ((Get-Date) - $since).TotalSeconds
  if ($left -gt 0) { Start-Sleep -Seconds ([int][math]::Ceiling($left)) }
}

function Say([string]$what) {
  Write-Host ""
  Write-Host ">>> $what" -ForegroundColor Cyan
}

if (-not (Test-Path $Exe)) { throw "Release binary not found at $Exe. Build it: cd src-tauri; cargo build --release --features tauri/custom-protocol" }
Get-Process ora-tray -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep 1

$exeInfo = Get-Item $Exe
Write-Host "Ora Tray measurement  |  $($exeInfo.FullName)  ($([math]::Round($exeInfo.Length/1MB,1)) MB)  |  $cores logical cores" -ForegroundColor Yellow

# 1. Cold start + idle
$proc = Start-Process $Exe -PassThru
Start-Sleep $SettleSeconds
$cold = Snap
Add-Row "Cold start: tray only, $SettleSeconds s after launch" $cold ("{0:N3} CPU-s for the whole startup" -f $cold.CpuSec)
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle, tray only ($CpuWindow s window)" (Snap) $cpu

if ($LongIdleSeconds -gt 0) {
  Write-Host "Measuring $LongIdleSeconds s of idle. Don't touch Ora..." -ForegroundColor DarkGray
  $cpu = Measure-Cpu $LongIdleSeconds
  Add-Row "Idle, tray only ($LongIdleSeconds s window)" (Snap) $cpu
}

# 2-4. Window scenarios. The script watches for each window itself (by title), so it only
#      measures while the window is really on screen. No need to touch this terminal.
Say "Press Ctrl+Shift+Space now. The Quick Capture bar should appear. Type: Send deck to Yash Friday 5pm  (don't press Enter yet)"
if (Wait-Window "Ora: Quick capture" $true) {
  Write-Host "    Bar is open. Measuring for 15 s... keep it open." -ForegroundColor DarkGray
  Add-Row "Quick Capture open (first WebView2 start, peak)" (Measure-Peak 15) "-"
}
Say "Now press Enter in the Quick Capture bar to save it."
[void](Wait-Window "Ora: Quick capture" $false)
$hiddenAt = Get-Date
Write-Host "    Saved. Measuring idle for ~2 min (warm, then freed)... don't touch Ora." -ForegroundColor DarkGray
Start-Sleep $SettleSeconds
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle, Quick Capture hidden < 60 s ago (kept warm)" (Snap) $cpu
Wait-Freed $hiddenAt
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle, Quick Capture hidden > 60 s ago (webview freed)" (Snap) $cpu

Say "Left-click the Ora icon in the taskbar tray (near the clock, maybe under the ^ arrow). The panel should open."
if (Wait-Window "Ora" $true) {
  Write-Host "    Panel is open. Measuring for 10 s... keep it open." -ForegroundColor DarkGray
  Add-Row "Tray panel open (peak)" (Measure-Peak 10) "-"
}
Say "In the panel, click Import (bottom left)."
if (Wait-Window "Import promises · Ora" $true) {
  Say "In the Import window click 'Email folder' and choose  C:\Users\shrus\ora-tray\test-data\emails  . Measuring for 30 s..."
  Add-Row "Bulk import (peak while scanning test-data)" (Measure-Peak 30) "-"
  Say "Close the Import window with its X."
  [void](Wait-Window "Import promises · Ora" $false 300)
}
Write-Host "    Measuring final idle (~2 min)... don't touch Ora." -ForegroundColor DarkGray
Wait-Freed (Get-Date)
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle after every window was used, > 60 s later (all webviews freed)" (Snap) $cpu

Stop-Process -Id $proc.Id -ErrorAction SilentlyContinue

$header = @(
  "Measured $(Get-Date -Format 'yyyy-MM-dd HH:mm') on $((Get-CimInstance Win32_OperatingSystem).Caption), $cores logical cores.",
  "Binary: $($exeInfo.Name), $([math]::Round($exeInfo.Length/1MB,1)) MB (release: LTO, stripped). Memory summed over ora-tray.exe and all child processes (WebView2).",
  "",
  "| Scenario | Processes | Working set | Private bytes | CPU |",
  "|---|---|---|---|---|"
)
($header + $rows) | Set-Content -Encoding utf8 measurements.md
Write-Host ""
Write-Host "Saved to measurements.md" -ForegroundColor Yellow
