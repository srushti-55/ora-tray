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

function Pause-For([string]$what) {
  Write-Host ""
  Write-Host ">>> $what" -ForegroundColor Cyan
  [void](Read-Host "    Then press Enter here")
}

if (-not (Test-Path $Exe)) { throw "Release binary not found at $Exe. Build it: cd src-tauri; cargo build --release" }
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

# 2. Quick Capture (first WebView2 launch). Popovers hide when you click back into this
#    terminal, so each "open" step samples the peak WHILE you have the window up.
Pause-For "Next: after pressing Enter, press Ctrl+Shift+Space within 5 s and type 'Send deck to Yash Friday 5pm'. Leave the bar open for ~15 s."
Add-Row "Quick Capture open (first WebView2 start, peak)" (Measure-Peak 15) "-"
Pause-For "Press Enter in the Quick Capture bar to save it (it hides), then come back here."
Start-Sleep $SettleSeconds
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle after Quick Capture (window hidden, webview kept)" (Snap) $cpu

# 3. Tray panel
Pause-For "Next: after pressing Enter, left-click the Ora tray icon within 5 s and leave the panel open for ~15 s."
Add-Row "Tray panel open (peak)" (Measure-Peak 15) "-"
Start-Sleep $SettleSeconds
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle after panel + capture used (both hidden)" (Snap) $cpu

# 4. Bulk import
Pause-For "Open the panel, click Import. In the Import window, click 'Email folder' so the picker opens, but DON'T choose yet."
Write-Host "    Now pick the test-data\emails folder (then import test-data\whatsapp_chat.txt too if you like). Sampling peak for 30 s..." -ForegroundColor Cyan
Add-Row "Bulk import (peak while scanning test-data)" (Measure-Peak 30) "-"
Pause-For "Close the Import window (X)."
Start-Sleep $SettleSeconds
$cpu = Measure-Cpu $CpuWindow
Add-Row "Idle after Import closed (its webview destroyed)" (Snap) $cpu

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
