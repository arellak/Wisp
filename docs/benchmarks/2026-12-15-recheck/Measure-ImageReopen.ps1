#requires -Version 7.4
# Run from the shell that started a dedicated Fast disk with Alpine and no containers.
# Each round stops and reopens that profile. The last session stays open.
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ProfileDirectory,
    [ValidateRange(1,100)] [int] $Rounds = 10
)

$ErrorActionPreference = 'Stop'
$module = Get-Module Wisp.Fast
if (!$module) { throw 'Start a dedicated Wisp Fast disk first.' }
$state = $module.SessionState.PSVariable.GetValue('FastProfile')
$root = (Get-Item -LiteralPath $ProfileDirectory).FullName
$guest = $state.Env.WISP_DISTRO
if (!$guest -or $guest -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$' -or
    $state.Env.WISP_HOME -ne $root -or $state.Env.WISP_FAST_DISK -ne '1') {
    throw 'The specified directory must be the currently open Fast disk.'
}
$start = @{
    Wisp = $state.Exe
    Bundle = $state.Env.WISP_DISTRO_BUNDLE
    Resources = $state.Env.WISP_RESOURCES
    ProfileDirectory = $root
    FastDisk = $true
}

function Assert-EmptyProfile {
    $left = Invoke-WispFast ps -a -q
    if ($LASTEXITCODE -ne 0 -or $left) { throw 'Use a dedicated profile with no containers.' }
}

function Read-ImageDirectory {
    $active = $module.SessionState.PSVariable.GetValue('FastProfile')
    if ($active.Env.WISP_DISTRO -cne $guest) { throw 'Fast profile identity changed.' }
    $query = 'cd /var/lib/wisp-fast-v1; test ! -e images-v1.json; ls -1 images'
    $names = @(& wsl.exe --distribution $guest --user root --exec sh -ec $query)
    if ($LASTEXITCODE -ne 0 -or $names.Count -ne 1 -or $names[0] -cnotmatch '^wf-[0-9a-f]{32}$') {
        throw 'Expected exactly one active image directory in the task cache.'
    }
    $names[0]
}

function Measure-PreparedImage {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $prepared = Invoke-WispFast task prepare alpine:latest
    $prepareMs = $clock.Elapsed.TotalMilliseconds
    if ($LASTEXITCODE -ne 0 -or $prepared -cne $image) { throw 'Alpine identity changed.' }
    $directory = Read-ImageDirectory
    $command = 'test ! -e /probe; test ! -e /tmp/private; echo dirty >/tmp/private; echo verified'
    $clock.Restart()
    $reply = Invoke-WispFast task run --prepared $image '--' sh -ec $command
    $firstMs = $clock.Elapsed.TotalMilliseconds
    if ($LASTEXITCODE -ne 0 -or $reply -cne 'verified') { throw 'Unexpected first task result.' }
    [pscustomobject]@{ Directory = $directory; Prepare = $prepareMs; First = $firstMs }
}

Assert-EmptyProfile
$image = Invoke-WispFast inspect --format '{{.Id}}' alpine:latest
if ($LASTEXITCODE -ne 0 -or $image -cnotmatch '^sha256:[0-9a-f]{64}$') {
    throw 'A local alpine:latest image is required.'
}
$initial = Measure-PreparedImage
for ($round = 0; $round -le $Rounds; $round++) {
    Assert-EmptyProfile
    $watch = [Diagnostics.Stopwatch]::StartNew()
    Stop-WispFast
    $shutdownMs = $watch.Elapsed.TotalMilliseconds
    $watch.Restart()
    Start-WispFast @start
    $null = Invoke-WispFast ps
    $reopenMs = $watch.Elapsed.TotalMilliseconds
    if ($LASTEXITCODE -ne 0) { throw 'Reopen failed.' }
    $current = Measure-PreparedImage
    if ($current.Directory -cne $initial.Directory) { throw 'The saved image was rebuilt.' }
    [pscustomobject]@{
        Round = $round
        ShutdownMs = $shutdownMs
        ReopenMs = $reopenMs
        PrepareMs = $current.Prepare
        FirstRunMs = $current.First
    }
}
