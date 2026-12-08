Measured 2026-12-08 11:23 on Microsoft Windows 11 Home Single Language, 12 logical cores.
Binary: ora-tray.exe, 11.3 MB (release: LTO, stripped). Memory summed over ora-tray.exe and all child processes (WebView2).

| Scenario | Processes | Working set | Private bytes | CPU |
|---|---|---|---|---|
| Cold start: tray only, 10 s after launch | 1 | **17.1 MB** | 3.8 MB | 0.031 CPU-s for the whole startup |
| Idle, tray only (30 s window) | 1 | **17.1 MB** | 3.8 MB | 0.000 CPU-s in 30 s = **0.00 %** of one core (0.000 % of all 12 cores) |
| Quick Capture open (first WebView2 start, peak) | 1 | **17.1 MB** | 3.8 MB | - |
| Idle after Quick Capture (window hidden, webview kept) | 1 | **17 MB** | 3.7 MB | 0.000 CPU-s in 30 s = **0.00 %** of one core (0.000 % of all 12 cores) |
| Tray panel open (peak) | 1 | **17 MB** | 3.7 MB | - |
| Idle after panel + capture used (both hidden) | 1 | **17 MB** | 3.7 MB | 0.000 CPU-s in 30 s = **0.00 %** of one core (0.000 % of all 12 cores) |
| Bulk import (peak while scanning test-data) | 7 | **398.4 MB** | 198.5 MB | - |
| Idle after Import closed (its webview destroyed) | 7 | **391.8 MB** | 187.8 MB | 0.063 CPU-s in 30 s = **0.21 %** of one core (0.017 % of all 12 cores) |
