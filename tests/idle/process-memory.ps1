# PowerShell 7, Windows. Dot-source; the caller owns launch, settling and teardown.
# Both counters are bytes. PrivateBytes is committed memory, not resident memory.
# Do not sum peak or median values across processes: aggregate each snapshot first.

function Resolve-IdleSample {
    param([int]$RootId, [int[]]$ExtraRootIds, [array]$Inventory, [array]$Counters)

    $processes = @{}
    $memory = @{}
    foreach ($row in $Inventory) { $processes[[int]$row.ProcessId] = $row }
    foreach ($row in $Counters) { $memory[[int]$row.IDProcess] = $row }

    # Breadth-first traversal: primary tree first. A service also reachable
    # from that tree (or named twice) must not be added again to the total.
    $seen = @{}
    $members = foreach ($root in (@($RootId) + @($ExtraRootIds))) {
        if ($seen.ContainsKey($root)) { continue }
        if (!$processes.ContainsKey($root)) { throw "Missing root process $root" }
        $pending = [Collections.Generic.Queue[int]]::new()
        $pending.Enqueue($root)
        while ($pending.Count) {
            $id = $pending.Dequeue()
            if ($seen.ContainsKey($id)) { continue }
            $seen[$id] = $true
            $process = $processes[$id]
            $counter = $memory[$id]
            if ($null -eq $process.CreationDate -or $null -eq $counter.WorkingSetPrivate -or
                $null -eq $counter.PrivateBytes) {
                throw "No complete memory counters for process $id"
            }
            $group = if ($id -eq $RootId) { 'app' } elseif ($root -eq $RootId) { 'children' } else { 'extra' }
            [pscustomobject]@{
                id = $id; parent = [int]$process.ParentProcessId; name = $process.Name
                started = $process.CreationDate; group = $group
                privateWorkingSet = [long]$counter.WorkingSetPrivate
                privateBytes = [long]$counter.PrivateBytes
            }
            foreach ($child in $Inventory) {
                if ($child.ParentProcessId -eq $id -and $child.CreationDate -ge $process.CreationDate) {
                    $pending.Enqueue($child.ProcessId)
                }
            }
        }
    }
    $totals = @{}
    foreach ($group in 'app', 'children', 'extra', 'total') {
        $resident = $committed = 0L
        foreach ($member in $members) {
            if ($group -eq 'total' -or $group -eq $member.group) {
                $resident += $member.privateWorkingSet
                $committed += $member.privateBytes
            }
        }
        $totals[$group] = @{ privateWorkingSet = $resident; privateBytes = $committed }
    }
    [pscustomobject]@{ members = @($members); totals = $totals }
}

function Measure-IdleMemory {
    param(
        [Parameter(Mandatory)][ValidateRange(1,2147483647)][int]$RootId,
        [Parameter(Mandatory)][string]$Phase,
        [int[]]$ExtraRootIds = @(),
        [ValidateRange(3,61)][int]$Samples = 5,
        [ValidateRange(1000,60000)][int]$IntervalMs = 1000,
        [scriptblock]$Verify = {}
    )
    $identity = @{}
    $readings = for ($i = 0; $i -lt $Samples; $i++) {
        if ($i) { Start-Sleep -Milliseconds $IntervalMs }
        $null = & $Verify
        $list = Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,CreationDate,Name -ErrorAction Stop
        $perf = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Property IDProcess,WorkingSetPrivate,PrivateBytes -ErrorAction Stop
        $sample = Resolve-IdleSample $RootId $ExtraRootIds $list $perf
        foreach ($member in $sample.members) {
            $id = $member.id
            if ($identity.ContainsKey($id) -and $identity[$id] -ne $member.started) {
                throw "Process $id was replaced during measurement"
            }
            $identity[$id] = $member.started
        }
        $null = & $Verify
        $sample
    }
    $summary = @{}
    foreach ($group in 'app', 'children', 'extra', 'total') {
        $summary[$group] = @{}
        foreach ($metric in 'privateWorkingSet', 'privateBytes') {
            $values = @($readings | ForEach-Object { $_.totals[$group][$metric] } | Sort-Object)
            $median = ($values[($Samples - 1) -shr 1] + $values[$Samples -shr 1]) / 2
            $summary[$group][$metric] = @{ min = $values[0]; median = $median; max = $values[-1] }
        }
    }
    [pscustomobject]@{ phase = $Phase; units = 'bytes'; summary = $summary; samples = $readings }
}
