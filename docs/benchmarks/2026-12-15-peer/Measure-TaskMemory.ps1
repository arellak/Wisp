#requires -Version 7.0
# Run in a dedicated, already started Fast disk with local Alpine.
# No lifecycle operations, pruning or global WSL changes.
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$module = Get-Module Wisp.Fast
if (!$module) { throw 'Import Wisp.Fast and start a dedicated Fast disk first.' }
$profileState = $module.SessionState.PSVariable.GetValue('FastProfile')
$guest = $profileState.Env.WISP_DISTRO
if (!$guest -or $guest -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$' -or
    $profileState.Env.WISP_FAST_DISK -ne '1') {
    throw 'Expected an active Fast disk session.'
}

function Read-AgentMemory([int]$completed) {
    $read = 'set -eu; set -- $(pidof wisp-agent); test "$#" = 1; echo "$1"; grep "^VmRSS:" "/proc/$1/status"'
    $raw = @(& wsl.exe --distribution $guest --user root --exec sh -ec $read)
    if ($LASTEXITCODE -ne 0 -or $raw.Count -ne 2 -or $raw[0] -notmatch '^\d+$' -or
        $raw[1] -notmatch '^VmRSS:\s*(\d+)\s*kB\s*$') {
        throw 'Unable to identify one running agent and its resident memory.'
    }
    [pscustomobject]@{
        Completed = $completed
        Agent = [int]$raw[0]
        ResidentKiB = [long]$Matches[1]
    }
}

$image = Invoke-WispFast task prepare --slots 4 alpine:latest
if ($LASTEXITCODE -ne 0 -or [string]$image -cnotmatch '^sha256:[a-f0-9]{64}$') {
    throw 'Expected a prepared Alpine image.'
}
$jobs = [object[]]::new(4)
foreach ($i in 0..3) {
    $jobs[$i] = [string[]]@('task','run','--prepared',$image,'--','/bin/echo','OK')
}
$start = Read-AgentMemory 0
$start
for ($group = 1; $group -le 800; $group++) {
    $results = @(Invoke-WispFastParallel -Commands $jobs)
    if ($LASTEXITCODE -ne 0 -or $results.Count -ne 4) { throw "Incomplete group $group" }
    foreach ($result in $results) {
        if ($result.ExitCode -ne 0 -or $result.Stderr.Length -ne 0 -or
            ($result.Stdout -join ',') -cne '79,75,10') {
            throw "Wrong output or status in group $group"
        }
    }
    if ($group % 100 -ne 0) { continue }
    $sample = Read-AgentMemory ($group * 4)
    if ($sample.Agent -ne $start.Agent) { throw 'Agent changed during measurement.' }
    $sample
    if ($group -eq 100) { $warm = $sample }
}
# Allow incidental variation. The original build kept over 13 MiB of
# additional resident memory between the warm and final observations.
$growthKiB = $sample.ResidentKiB - $warm.ResidentKiB
if ($growthKiB -gt 8192) {
    throw "Agent RSS increased by $growthKiB KiB between tasks 400 and 3200 (limit 8192 KiB)."
}
