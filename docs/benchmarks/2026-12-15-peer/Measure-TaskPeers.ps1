#requires -Version 7.4
# Run in a dedicated, already started Fast disk with local Alpine.
# Emits timing records. Rounds -1 and 0 are warmups. The four ports must be free.
[CmdletBinding()]
param(
    [ValidateRange(1,1000)][int]$Rounds = 30,
    [int]$Seed = 73267
)
$ErrorActionPreference = 'Stop'
$module = Get-Module Wisp.Fast
if (!$module) { throw 'Import Wisp.Fast and start a dedicated Fast disk first.' }
$session = $module.SessionState.PSVariable.GetValue('FastProfile')
if ($session.Env.WISP_FAST_DISK -ne '1' -or
    $session.Env.WISP_DISTRO -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$') {
    throw 'Expected an active Fast disk session.'
}

function Invoke-Checked([string[]]$Command) {
    $result = Invoke-WispFast @Command
    if ($LASTEXITCODE -ne 0) { throw "Command failed with exit $LASTEXITCODE" }
    $result
}

function New-TaskArgs([string]$Mode, [int]$Port, [string[]]$Command, [switch]$Tag) {
    $argv = @('task','run')
    if (!$Tag) { $argv += '--prepared' }
    if ($Mode -ne 'offline') {
        $argv += @('--peer',"$Port")
        if ($Mode.StartsWith('bridge')) { $argv += '--bridge' }
        if ($Mode.EndsWith('-fresh')) { $argv += '--fresh-network' }
    }
    $argv += if ($Tag) { 'alpine:latest' } else { $image }
    $argv + @('--') + $Command
}

function New-Sample([string]$Name, [int]$Round, [double]$Ms) {
    [pscustomobject]@{
        Work = $Name
        Round = $Round
        Ms = $Ms.ToString('0.0000',[Globalization.CultureInfo]::InvariantCulture)
    }
}

function Measure-Serial([string]$Name, [int]$Round, [string[]]$Command) {
    $expect = if ($Name.EndsWith('http')) { 'reply-18181' } elseif ($Name.EndsWith('echo')) { 'OK' } else { '' }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $answer = Invoke-WispFast @Command
    $clock.Stop()
    if ($LASTEXITCODE -ne 0 -or ($answer -join "`n") -cne $expect) { throw "$Name failed in round $Round" }
    New-Sample $Name $Round $clock.Elapsed.TotalMilliseconds
}

function Measure-Four([string]$Mode, [int]$Round, [object[]]$Jobs) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $results = @(Invoke-WispFastParallel -Commands $Jobs)
    $clock.Stop()
    if ($LASTEXITCODE -ne 0 -or $results.Count -ne 4) { throw "Incomplete group in round $Round" }
    foreach ($i in 0..3) {
        $resp = $results[$i]
        $actual = [Text.Encoding]::UTF8.GetString($resp.Stdout).TrimEnd()
        if ($resp.ExitCode -ne 0 -or $actual -cne "reply-$(18181 + $i)") {
            throw "$Mode job $i failed in round $Round"
        }
    }
    New-Sample "four-$Mode-http" $Round $clock.Elapsed.TotalMilliseconds
}

# One listener per port. Each response identifies its actual destination.
$serve = @'
set -eu
serve_one(){
    port=$1
    fifo=/tmp/request.$port
    mkfifo "$fifo"
    while true; do
        {
          { IFS= read -r line; while IFS= read -r key; do test "$key" != "$(printf '\r')" || break; done; } < "$fifo"
          case "$line" in
             'GET /ok HTTP/'*) token="reply-$port" ;;
             *) token=bad ;;
          esac
          printf 'HTTP/1.1 200 OK\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#token}" "$token"
        } | nc -n -l -p "$port" > "$fifo" || true
    done
}
for p in 18181 18182 18183 18184; do serve_one "$p" & done
wait
'@
$server = 'peer-bench-' + [guid]::NewGuid().ToString('N')
$start = @('forward','run','--name',$server,'--init','-d','--pull=never')
foreach ($p in 18181..18184) { $start += @('-p',"127.0.0.1:${p}:$p") }
$null = Invoke-Checked ($start + @('alpine:latest','sh','-ec',$serve.Replace("`r","")))
try {
    foreach ($p in 18181..18184) {
        $value = Invoke-Checked @('exec',$server,'wget','-qO-',"http://127.0.0.1:$p/ok")
        if ($value -cne "reply-$p") { throw "Invalid service on port $p" }
    }
    $address = Invoke-Checked @('inspect','--format','{{.NetworkSettings.Networks.bridge.IPAddress}}',$server)
    if ($address -notmatch '^\d+\.\d+\.\d+\.\d+$' -or ![Net.IPAddress]::TryParse($address,[ref]$null)) {
        throw 'Missing bridge address.'
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $image = Invoke-Checked @('task','prepare','--slots','4','alpine:latest')
    $clock.Stop()
    if ([string]$image -cnotmatch '^sha256:[a-f0-9]{64}$') { throw 'Expected a prepared image.' }
    New-Sample 'prepare' 0 $clock.Elapsed.TotalMilliseconds

    $http = @('/bin/sh','-ec','exec wget -qO- "http://$WISP_PEER/ok"')
    $echoJob = @('/bin/echo','OK')
    $noOutput = @('/bin/true')
    $commands = [ordered]@{}
    $commands['task-offline-echo'] = @(New-TaskArgs offline 0 $echoJob)
    $commands['task-offline-true'] = @(New-TaskArgs offline 0 $noOutput)
    foreach ($mode in @('local','local-fresh','bridge','bridge-fresh')) {
        $commands["task-$mode-http"] = @(New-TaskArgs $mode 18181 $http)
        $commands["task-$mode-echo"] = @(New-TaskArgs $mode 18181 $echoJob)
    }
    $batches = @{}
    foreach ($mode in @('local','bridge')) {
        $commands["task-$mode-true"] = @(New-TaskArgs $mode 18181 $noOutput)
        $commands["task-$mode-tag-http"] = @(New-TaskArgs $mode 18181 $http -Tag)
        $batches[$mode] = [object[]]::new(4)
        foreach ($i in 0..3) { $batches[$mode][$i] = [string[]]@(New-TaskArgs $mode (18181 + $i) $http) }
    }
    $commands['docker-http'] = @('run','--rm','--pull=never','alpine:latest','/bin/sh','-ec',"exec wget -qO- http://${address}:18181/ok")
    $commands['docker-echo'] = @('run','--rm','--pull=never','alpine:latest','/bin/echo','OK')
    $commands['docker-true'] = @('run','--rm','alpine','true')

    foreach ($mode in @('local','bridge')) {
        Measure-Serial "first-$mode-http" -3 $commands["task-$mode-http"]
    }
    $rng = [Random]::new($Seed)
    $names = [string[]]@($commands.Keys)
    for ($round = -1; $round -le $Rounds; $round++) {
        $rng.Shuffle[string]($names)
        foreach ($name in $names) { Measure-Serial $name $round $commands[$name] }
    }
    for ($round = -1; $round -le $Rounds; $round++) {
        $order = if ($round % 2 -eq 0) { @('local','bridge') } else { @('bridge','local') }
        foreach ($mode in $order) { Measure-Four $mode $round $batches[$mode] }
    }
} finally {
    $null = Invoke-Checked @('rm','-f',$server)
}
