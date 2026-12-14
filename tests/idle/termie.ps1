# Run on Windows in a fresh test account, from the repository root.
#   cargo build --release --locked
#   powershell -File tests\idle\termie.ps1
# One visible cmd tab + the configured warm pool; no borrowed Termie instance.
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\..\target\release\termie.exe'),
    [ValidateRange(5,90)][int]$SettleSeconds = 15
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/process-memory.ps1"

if ($env:OS -ne 'Windows_NT') { throw 'A real Windows session is required' }
if (Get-Process -Name termie -ErrorAction SilentlyContinue) { throw 'Termie is already running' }

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class IdleWindow {
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")] public static extern IntPtr SendMessageTimeout(
        IntPtr hwnd, uint msg, UIntPtr w, IntPtr l, uint flags, uint timeout, out UIntPtr result);
}
'@

function Assert-Window([bool]$Minimized) {
    $owner = [uint32]0
    $null = [IdleWindow]::GetWindowThreadProcessId($handle, [ref]$owner)
    if ($app.HasExited -or $owner -ne $app.Id -or ![IdleWindow]::IsWindowVisible($handle) -or
        [IdleWindow]::IsIconic($handle) -ne $Minimized) {
        throw 'Termie window missing or in the wrong state'
    }
}

function Assert-Responsive {
    $result = [UIntPtr]::Zero
    # WM_NULL with SMTO_ABORTIFHUNG, outside the measurement window.
    if ([IdleWindow]::SendMessageTimeout($handle, 0, [UIntPtr]::Zero, [IntPtr]::Zero, 2, 2000, [ref]$result) -eq [IntPtr]::Zero) {
        throw 'Termie window did not respond'
    }
}

function Record-Phase([string]$Phase, [bool]$Minimized) {
    Start-Sleep -Seconds $SettleSeconds
    $report = Measure-IdleMemory -RootId $app.Id -Phase $Phase -Verify { Assert-Window $Minimized }
    foreach ($sample in $report.samples) {
        if (!($sample.members | Where-Object { $_.group -eq 'children' -and $_.name -eq 'cmd.exe' })) {
            throw 'The expected shell is missing'
        }
    }
    $report | ConvertTo-Json -Depth 9 -Compress
}

$info = [Diagnostics.ProcessStartInfo]::new()
$info.FileName = (Resolve-Path -LiteralPath $Exe).Path
$info.Arguments = '--shell cmd'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$timer = [Diagnostics.Stopwatch]::StartNew()
$app = [Diagnostics.Process]::Start($info)
try {
    do {
        if ($app.HasExited -or $timer.Elapsed.TotalSeconds -gt 45) { throw 'No Termie window: check desktop and GPU support' }
        $app.Refresh()
        $handle = $app.MainWindowHandle
        if (!$handle.ToInt64()) { Start-Sleep -Milliseconds 50 }
    } until ($handle.ToInt64())
    Assert-Window $false
    Assert-Responsive
    Write-Output "First responsive window (ms): $($timer.ElapsedMilliseconds)"
    Record-Phase 'visible' $false

    if (![IdleWindow]::ShowWindowAsync($handle, 6)) { throw 'Could not request minimize' }
    Record-Phase 'minimized' $true

    $timer.Restart()
    if (![IdleWindow]::ShowWindowAsync($handle, 9)) { throw 'Could not request restore' }
    while ([IdleWindow]::IsIconic($handle)) {
        if ($timer.Elapsed.TotalSeconds -gt 10) { throw 'Restore timed out' }
        Start-Sleep -Milliseconds 20
    }
    Assert-Window $false
    Assert-Responsive
    Write-Output "Responsive after restore (ms): $($timer.ElapsedMilliseconds)"
    Record-Phase 'restored' $false
} finally {
    if (!$app.HasExited) {
        $null = $app.CloseMainWindow()
        if (!$app.WaitForExit(5000)) { $app.Kill() }
    }
    $app.Dispose()
}
