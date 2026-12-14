# Run on Windows in a fresh test account, from the repository root.
#   cargo build --release --locked
#   powershell -File tests\idle\termie.ps1
# One visible cmd tab + the configured warm pool; no borrowed Termie instance.
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\..\target\release\termie.exe'),
    [ValidateRange(5,90)][int]$SettleSeconds = 15,
    [ValidateRange(0,2)][int]$ExpectedCmdCount = 0,
    [switch]$CheckOverlap
)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/process-memory.ps1"

if ($env:OS -ne 'Windows_NT') { throw 'A real Windows session is required' }
if (Get-Process -Name termie -ErrorAction SilentlyContinue) { throw 'Termie is already running' }

if (!('IdleWindow' -as [type])) {
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class IdleWindow {
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr SendMessageTimeout(
        IntPtr hwnd, uint msg, UIntPtr w, IntPtr l, uint flags, uint timeout, out UIntPtr result);
    public static bool Ping(IntPtr hwnd) {
        UIntPtr result;
        return SendMessageTimeout(hwnd, 0, UIntPtr.Zero, IntPtr.Zero, 2, 2000, out result) != IntPtr.Zero;
    }
}
'@
}

function Assert-Window([bool]$Minimized) {
    $owner = [uint32]0
    $null = [IdleWindow]::GetWindowThreadProcessId($handle, [ref]$owner)
    if ($app.HasExited -or $owner -ne $app.Id -or ![IdleWindow]::IsWindowVisible($handle) -or
        [IdleWindow]::IsIconic($handle) -ne $Minimized) {
        throw 'Termie window missing or in the wrong state'
    }
}

function Assert-Responsive {
    # A software GPU can still be compiling shaders on first display.
    # Require a successful WM_NULL exchange before measuring anything.
    $wait = [Diagnostics.Stopwatch]::StartNew()
    while (![IdleWindow]::Ping($handle)) {
        if ($app.HasExited -or $wait.Elapsed.TotalSeconds -gt 20) { throw 'Termie window did not respond' }
        Start-Sleep -Milliseconds 100
    }
}

function Test-OverlappingRoots([int]$Root) {
    # Separately sample the harness as an extra root *after* the actual
    # benchmark. Its tree includes Termie, which must count only once.
    $live = Measure-IdleMemory -RootId $Root -ExtraRootIds @($PID, $Root, $PID) -Phase 'overlap' -Samples 3
    foreach ($sample in $live.samples) {
        $ids = @($sample.members.id | Sort-Object -Unique)
        $harness = @($sample.members | Where-Object { $_.id -eq $PID -and $_.group -eq 'extra' })
        if ($ids.Count -ne $sample.members.Count -or $harness.Count -ne 1 -or
            $sample.totals.app.privateWorkingSet -le 0 -or $sample.totals.children.privateWorkingSet -le 0 -or
            $sample.totals.extra.privateWorkingSet -le 0) {
            throw 'Live process tree or extra root was counted incorrectly'
        }
    }
    Write-Output 'Live nested roots and duplicate IDs passed'
}

function Record-Phase([string]$Phase, [bool]$Minimized) {
    Start-Sleep -Seconds $SettleSeconds
    $report = Measure-IdleMemory -RootId $app.Id -Phase $Phase -Verify { Assert-Window $Minimized }
    foreach ($sample in $report.samples) {
        $shells = @($sample.members | Where-Object { $_.group -eq 'children' -and $_.name -eq 'cmd.exe' })
        if (!$shells.Count -or ($ExpectedCmdCount -and $shells.Count -ne $ExpectedCmdCount)) {
            throw "Unexpected number of cmd shells: $($shells.Count)"
        }
    }
    $report | ConvertTo-Json -Depth 9 -Compress
}

$info = [Diagnostics.ProcessStartInfo]::new()
$info.FileName = (Resolve-Path -LiteralPath $Exe).Path
$info.Arguments = '--shell cmd'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$timings = [IO.Path]::GetTempFileName()
$info.EnvironmentVariables['TERMIE_TIMING'] = $timings
$timer = [Diagnostics.Stopwatch]::StartNew()
$app = [Diagnostics.Process]::Start($info)
try {
    do {
        if ($app.HasExited -or $timer.Elapsed.TotalSeconds -gt 45) { throw 'Termie window or shell output missing: check desktop, GPU and shell support' }
        # A visible window alone can also be a dialog during GPU setup.
        $shown = Select-String -LiteralPath $timings -Pattern ' ms  window shown$' -Quiet
        $output = Select-String -LiteralPath $timings -Pattern ' ms  first pane output$' -Quiet
        $app.Refresh()
        $handle = $app.MainWindowHandle
        if (!$shown -or !$output -or !$handle.ToInt64()) { Start-Sleep -Milliseconds 50 }
    } until ($shown -and $output -and $handle.ToInt64())
    Assert-Window $false
    Assert-Responsive
    Write-Output "Responsive window with shell output (ms): $($timer.ElapsedMilliseconds)"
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
    if ($CheckOverlap) { Test-OverlappingRoots $app.Id }
} finally {
    if (!$app.HasExited) {
        $null = $app.CloseMainWindow()
        if (!$app.WaitForExit(5000)) {
            $app.Kill()
            if (!$app.WaitForExit(5000)) { throw 'Termie did not exit' }
        }
    }
    $app.Dispose()
    Get-Content -LiteralPath $timings | Where-Object { $_ -match '^\s*[\d.]+ ms  (process start|window created|renderer ready \(gpu init\)|window shown|first pane output|system fonts scanned|gpu bytes reserved=\d+ allocated=\d+)$' }
    Remove-Item -LiteralPath $timings
}
# Hash after the measurement to avoid warming the executable before launch.
Write-Output ("Binary SHA256: {0}; Windows: {1}; settling: {2}s" -f (Get-FileHash -LiteralPath $info.FileName -Algorithm SHA256).Hash, [Environment]::OSVersion.Version, $SettleSeconds)
