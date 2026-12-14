# Run in a disposable Windows account with shell=cmd and restore_on_launch=false.
# The built-in timer covers tab setup, NOT time to an interactive prompt.
param(
    [ValidateSet('warm pool', 'fresh spawn')][string]$Expected = 'warm pool',
    [string]$Exe = (Join-Path $PSScriptRoot '..\..\target\release\termie.exe')
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'A real Windows session is required' }
if (Get-Process -Name termie -ErrorAction SilentlyContinue) { throw 'Termie is already running' }

$info = [Diagnostics.ProcessStartInfo]::new()
$info.FileName = (Resolve-Path -LiteralPath $Exe).Path
# A launch from the executable directory uses the asynchronous first tab.
$info.WorkingDirectory = Split-Path -Parent $info.FileName
$info.Arguments = '--drive "' + (Join-Path $PSScriptRoot 'new-tab.txt') + '"'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
foreach ($trial in 1..3) {
    $timings = [IO.Path]::GetTempFileName()
    $info.EnvironmentVariables['TERMIE_TIMING'] = $timings
    $app = [Diagnostics.Process]::Start($info)
    try {
        if (!$app.WaitForExit(45000)) { throw 'Tab test timed out' }
        if ($app.ExitCode -ne 0) { throw "Tab test failed: $($app.ExitCode)" }
        $log = Get-Content -LiteralPath $timings
        if (!($log -match ' ms  first shell on screen$')) { throw 'First tab did not start asynchronously' }
        $line = $log -match ' ms  new tab \((warm pool|fresh spawn)\) in [\d.]+ms$'
        if (@($line).Count -ne 1 -or !$line[0].Contains("($Expected)")) { throw "Expected one new tab via $Expected" }
        Write-Output "Trial $trial tab setup: $($line[0])"
    } finally {
        if (!$app.HasExited) { $app.Kill() }
        $app.Dispose()
        Remove-Item -LiteralPath $timings
    }
}
