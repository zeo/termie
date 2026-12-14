$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/process-memory.ps1"

# Fixture with grandchildren, a separately rooted service, a stale parent
# ID, and a duplicate service already reachable from the main tree.
function Get-CimInstance {
    param($ClassName, $Property, $ErrorAction)
    if ($ClassName -eq 'Win32_Process') {
        foreach ($p in @(@(1,0,10), @(2,1,11), @(3,2,12), @(4,0,5), @(5,4,10), @(6,1,9))) {
            [pscustomobject]@{ ProcessId=$p[0]; ParentProcessId=$p[1]; CreationDate=$p[2]; Name="test-$($p[0])" }
        }
    } else {
        $script:n++
        foreach ($id in 1..6) {
            [pscustomobject]@{ IDProcess=$id; WorkingSetPrivate=($id * $script:n); PrivateBytes=($id * 1000000000L) }
        }
    }
}
$script:n = 0
$script:verified = 0
$r = Measure-IdleMemory -RootId 1 -ExtraRootIds @(4,2,4,1) -Phase 'fixture' -Samples 3 -Verify { $script:verified++ }
if ($r.samples[0].members.Count -ne 5 -or $r.summary.app.privateWorkingSet.median -ne 2 -or
    $r.summary.children.privateWorkingSet.median -ne 10 -or $r.summary.extra.privateWorkingSet.median -ne 18 -or
    $r.summary.total.privateWorkingSet.median -ne 30 -or $r.summary.total.privateBytes.median -ne 15000000000L -or
    $r.summary.total.privateWorkingSet.min -ne 15 -or $r.summary.total.privateWorkingSet.max -ne 45 -or
    $script:verified -ne 6) { throw 'Incorrect process-tree accounting' }
$single = Resolve-IdleSample 4 @() (Get-CimInstance Win32_Process) (Get-CimInstance perf)
if ($single.members.Count -ne 2 -or $single.totals.extra.privateBytes -ne 0) { throw 'Unexpected extra root' }
try { Resolve-IdleSample 1 @() (Get-CimInstance Win32_Process) @(); throw 'Accepted incomplete sample' }
catch { if ($_.Exception.Message -notlike 'No complete memory counters*') { throw } }
'Memory sampler fixtures passed'
