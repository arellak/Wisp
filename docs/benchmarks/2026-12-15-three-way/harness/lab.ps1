#requires -Version 7.4
# Run only via run.py in a child process on the local Windows x64 test host.
[CmdletBinding()]
param(
 [Parameter(Mandatory)][ValidateSet('stock','shim','fast','resident','archive','runc','wisp','crun','wisp-crun')][string]$Edition,
 [Parameter(Mandatory)][string]$EditionRoot,
 [Parameter(Mandatory)][string]$FastRoot,
 [Parameter(Mandatory)][string]$Result,
 [Parameter(Mandatory)][ValidatePattern('^[a-z0-9,-]+$')][string]$Blocks,
 [ValidateRange(1,100)][int]$N=5,
 [ValidateRange(0,30)][int]$Reopens=0,
 [ValidateRange(1,120)][int]$Seconds=30,
 [ValidateSet('nftables','iptables')][string]$Firewall='nftables',
 [ValidateRange(1,1000)][int]$Seed=1
)
$ErrorActionPreference='Stop'
[Threading.Thread]::CurrentThread.CurrentCulture=[Globalization.CultureInfo]::InvariantCulture
$blocksList=@($Blocks.Split(','))
foreach($section in $blocksList) {
 if ($section -notin @('core','parallel','services','transfer','network','compose','builds','layers','ioextra','http','api','resources','tasks','peers','cycle','probe','persistence','boot','idle','workflow','repeat')) {throw "Unknown section $section"}
 if ($section -in @('tasks','peers','cycle') -and $Edition -ne 'resident'){throw "Needs resident client"}
}
foreach($key in [Environment]::GetEnvironmentVariables().Keys) {
 if ($key -match '^(WISP|DOCKER|BUILDX|BUILDKIT|COMPOSE)_') { [Environment]::SetEnvironmentVariable($key,$null,'Process') }
}
$env:WSL_UTF8='1'
$env:COMPOSE_ANSI='never'
$env:BUILDKIT_PROGRESS='plain'
$editionDir=(Get-Item -LiteralPath $EditionRoot).FullName
$root=(Get-Item -LiteralPath $FastRoot).FullName
$script:sessionFolder=(Get-Item -LiteralPath $Result).FullName
$initial=Get-Content -LiteralPath (Join-Path $PSScriptRoot 'versions.json') -Raw | ConvertFrom-Json
$fastEdition=$Edition -notin @('stock','shim')
$useFastVhd=$fastEdition -and $Edition -ne 'archive'
$resident=$Edition -eq 'resident'
$nameKey=if ($fastEdition){'fast'}else{$Edition}
$idInfo=$initial.$nameKey
$DefaultRuntime=if ($Edition -in @('runc','wisp','crun','wisp-crun')){$Edition}else{$idInfo.runtime}
$pathType=if ($resident){'fast'}else{'docker'}
$dist=Join-Path $root 'dist'
$clientBin=Join-Path $dist 'bin\docker.exe'
$dockerExe=$clientBin
$wispExe=Join-Path $editionDir 'target\release\wisp.exe'
$daemonPath=Join-Path $editionDir 'target\release\wispd.exe'
$modulePath=Join-Path $root 'crates\wisp-cli\src\fast\Wisp.Fast.psm1'
$distroDir=if ($fastEdition){Join-Path $editionDir 'dist\fast'}else{Join-Path $editionDir 'dist'}
$distroBase=Join-Path $distroDir ('wisp-distro-'+$idInfo.distro)
$bundleFile=$distroBase+'.tar.gz'
$manifest=$distroBase+'.manifest.txt'
$fixture=Join-Path $root '.cache\downloads\alpine-minirootfs-3.25.0-x86_64.tar.gz'
$validation=@{'wisp.exe'=$wispExe;'wispd.exe'=$daemonPath;'docker.exe'=$dockerExe;'docker-buildx.exe'=(Join-Path $dist 'cli-plugins/docker-buildx.exe');'docker-compose.exe'=(Join-Path $dist 'cli-plugins/docker-compose.exe');'wisp-distro.tar.gz'=$bundleFile}
if ($fastEdition) {$validation['wisp-distro.vhdx']=$distroBase+'.vhdx';$validation['Wisp.Fast.psm1']=$modulePath}
foreach ($entry in $validation.GetEnumerator()){
 if ((Get-FileHash -LiteralPath $entry.Value).Hash -ne $idInfo.files.($entry.Key)) {throw "Mismatched $($entry.Key)"}
}
if ((Get-FileHash -LiteralPath $fixture).Hash -ne '2ca566adec81d9e0002c2a50366c3a139236bfc9b5763165fd02809613bab568') {throw 'Bad Alpine archive'}
function Test-Resources {
 $os=Get-CimInstance Win32_OperatingSystem
 if ($os.FreePhysicalMemory -lt 6MB -or $os.FreeVirtualMemory -lt 6MB -or (Get-PSDrive C).Free -lt 30GB -or (Get-PSDrive G).Free -lt 30GB) {throw 'Insufficient host headroom'}
 Write-Host "Free GiB $([math]::Round($os.FreePhysicalMemory/1MB,1)), $(@(Get-Process cargo,rustc,link,cl -ErrorAction SilentlyContinue).Count) compiler processes."
}
Test-Resources
$token=[Guid]::NewGuid().ToString('N')
$temp=[IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\')
if ([IO.Path]::GetPathRoot($temp) -ne 'C:\') {throw 'Expected temporary home on C'}
$labRoot=Join-Path $temp "wisp-test-bench-$token"
if (Test-Path -LiteralPath $labRoot) {throw 'Collision'}
$profilePath=Join-Path $labRoot 'home'
$marker=Join-Path $profilePath 'fast-profile.json'
$dockerConfig=Join-Path $profilePath 'docker'
$configPath=Join-Path $profilePath 'config\config.toml'
$fast=@{Wisp=$wispExe;Bundle=$bundleFile;Resources=$dist;ProfileDirectory=$profilePath;Runtime=$DefaultRuntime;FirewallBackend=$Firewall;FastDisk=$useFastVhd}
$script:daemon=$null
$script:opened=$false
$script:inModule=$false
$script:guestName=''
$script:endpoint=''
$script:client=$null
$script:startedAt=0
$script:installMs=0
$script:rootSetupMs=0
$Updated=$true
$Ram=0
$FastDisk=$useFastVhd
$Label="compare$Seed"
function Read-LabDistros([switch]$Running) {
 $opt=if($Running){@('--list','--running','--quiet')}else{@('--list','--quiet')}
 $list=(& wsl.exe @opt) -replace "`0",''
 if ($LASTEXITCODE -ne 0) {throw 'WSL inventory failed'}
 @($list | ForEach-Object {$_.Trim()} | Where-Object {$_ -match '^wisp-test-fast-[a-f0-9]{32}$'})
}
function Get-LabName {
 $identity=Get-Content -LiteralPath $marker -Raw | ConvertFrom-Json
 if ($identity.id -cnotmatch '^[0-9a-f]{32}$' -or $identity.root -cne $profilePath) {throw 'Invalid profile identity'}
 $guest='wisp-test-fast-'+$identity.id
 if ($before -contains $guest -or ($script:guestName -and $script:guestName -cne $guest)) {throw 'Wrong or pre-existing guest'}
 $guest
}
function Set-LabIdentity {
 $script:guestName=Get-LabName
 $script:endpoint='npipe:////./pipe/'+$script:guestName+'-docker'
 $script:runtimeEnv=@{
  WISP_HOME=$profilePath;WISP_DISTRO=$script:guestName;WISP_IPC_ENDPOINT=($script:guestName+'-control')
  WISP_DOCKER_PIPE=($script:guestName+'-docker');WISP_DISTRO_BUNDLE=$bundleFile;WISP_RESOURCES=$dist
  DOCKER_CONFIG=$dockerConfig;WISP_LOG='info'
 }
 if($fastEdition){
     $script:runtimeEnv.WISP_FAST_DISK=if($useFastVhd){'1'}else{'0'}
     $script:runtimeEnv.WISP_FAST_EGRESS='0';$script:runtimeEnv.WISP_FAST_EPHEMERAL_MIB='0'
 }
}
function Assert-LabRegistration {
 $owned=Get-LabName
 $items=@(Get-ChildItem -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Lxss' | Where-Object {$_.GetValue('DistributionName') -ceq $owned})
 if ($items.Count -ne 1){throw 'Missing unique registration'}
 $basePath=[IO.Path]::GetFullPath($items[0].GetValue('BasePath').Replace('\\?\',''))
 if (!$basePath.StartsWith($profilePath+'\',[StringComparison]::OrdinalIgnoreCase)) {throw 'Registered path outside disposable profile'}
}
function Invoke-LabGuest([string[]]$GuestArgv) {
 if ($guestName -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$' -or $guestName -cne (Get-LabName)) {throw 'Guest mismatch'}
 $reply=& wsl.exe --distribution $guestName --user root --exec @GuestArgv
 if ($LASTEXITCODE -ne 0) {throw "Guest command failed with $LASTEXITCODE"}
 $reply
}
function Initialize-Legacy {
 $id=[guid]::NewGuid().ToString('N')
 $disk=Join-Path $profilePath 'data\distro'
 foreach ($dir in @($dockerConfig,$disk,(Split-Path -Parent $configPath))) {$null=[IO.Directory]::CreateDirectory($dir)}
 @{id=$id;root=$profilePath} | ConvertTo-Json | Set-Content -LiteralPath $marker
 Set-LabIdentity
 @{cliPluginsExtraDirs=@((Join-Path $dist 'cli-plugins'))} | ConvertTo-Json | Set-Content -LiteralPath "$dockerConfig\config.json"
 @"
[general]
telemetry = false
notifications = false
start_at_login = false
[ui]
tray = false
[updates]
check = false
[engine]
idle_timeout = "0"
transport = "hvsocket"
start_at_login = false
lazy_start = true
[resources]
memory_max = "2GiB"
[docker]
manage_context = false
forward_udp = false
inject_host_docker_internal = false
[docker.daemon]
host-gateway-ip = "192.0.2.1"
firewall-backend = "$Firewall"
default-runtime = "$DefaultRuntime"
"@ | Set-Content -LiteralPath $configPath
 $t=[Diagnostics.Stopwatch]::StartNew()
 & wsl.exe --import $guestName $disk $bundleFile --version 2
 $script:installMs=$t.Elapsed.TotalMilliseconds
 if ($LASTEXITCODE) {throw 'Disposable import failed'}
 Assert-LabRegistration
 # These releases predate --isolated-network in Fast. Give only the throwaway copy a network namespace before the first daemon launch.
 $protect=@'
set -eu
cd /usr/local/bin
test -x unshare || test -x /usr/bin/unshare
test ! -e wisp-agent.real
cp wisp-agent wisp-agent.real
cat >wisp-agent <<'WRAPPER'
#!/bin/sh
exec /usr/bin/unshare -n /bin/sh -ec '/bin/busybox ip link set lo up; exec /usr/local/bin/wisp-agent.real "$@"' private-wisp "$@"
WRAPPER
chmod 755 wisp-agent
test -x wisp-agent.real
grep -F 'unshare -n' wisp-agent
grep '^BUILD_COMMIT=' /etc/wisp-release
sha256sum wisp-agent.real
'@
 $proof=Invoke-LabGuest @('sh','-ec',$protect.Replace("`r",''))
 $expectedHash=((Get-Content -LiteralPath $manifest | Where-Object {$_ -match '^/usr/local/bin/wisp-agent\s'}) -split ' ')[-1]
 if ($proof[0] -notlike '*unshare -n*' -or $proof[1] -ne ('BUILD_COMMIT='+$idInfo.commit.Substring(0,12)) -or $proof[2].Split(' ')[0] -cne $expectedHash){throw "Legacy release identity mismatch: $proof"}
 & wsl.exe --terminate $guestName
 if ($LASTEXITCODE -ne 0 -or @(Read-LabDistros -Running) -contains $guestName) {throw 'Private guest not stopped'}
 $script:rootSetupMs=$t.Elapsed.TotalMilliseconds
}
function New-HostCall([string]$exe,[string[]]$words) {
 if($script:guestName -cne (Get-LabName) -or $script:runtimeEnv.WISP_DISTRO -cne $guestName -or $script:runtimeEnv.WISP_HOME -cne $profilePath) {throw 'Host tool identity mismatch'}
 $si=[Diagnostics.ProcessStartInfo]::new()
 $si.FileName=$exe
 $si.UseShellExecute=$false
 $si.CreateNoWindow=$true
 $si.RedirectStandardOutput=$true
 $si.RedirectStandardError=$true
 foreach($k in $script:runtimeEnv.Keys) {$si.Environment[$k]=$script:runtimeEnv[$k]}
 foreach ($arg in $words) {$si.ArgumentList.Add($arg)}
 $si
}
function Get-ProfileDaemon {
 $matchesNow=@(Get-Process -Name wispd -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $daemonPath -and $_.Id -notin $preexisting })
 if ($matchesNow.Count -ne 1) {throw 'Expected one new private daemon'}
 $matchesNow[0]
}
function Wait-EnginePipe {
 $deadline=[datetime]::UtcNow.AddSeconds(12)
 $ipc=[IO.Pipes.NamedPipeClientStream]::new('.',($guestName+'-control'),[IO.Pipes.PipeDirection]::InOut)
 try {
   while(!$ipc.IsConnected) {
     if($script:daemon.HasExited -or [datetime]::UtcNow -gt $deadline) {throw 'Private daemon failed to open the control pipe'}
     try {$ipc.Connect(100)} catch [TimeoutException] {}
   }
   if ($script:daemon.HasExited) {throw 'Daemon exited before serving IPC'}
 } finally {$ipc.Dispose()}
}
function Start-LabEngine([string]$phase) {
 if ($script:opened) {throw 'Expected one active Wisp test session'}
 $vm=[bool](Get-Process vmmemWSL -ErrorAction SilentlyContinue)
 $useModule=($resident -or ($fastEdition -and $phase -eq 'new'))
 $script:inModule=$useModule
 $script:client=$null
 $started=[datetime]::UtcNow
 if($useModule) {
    $clock=[Diagnostics.Stopwatch]::StartNew()
    $script:opened=$true
    Start-WispFast @fast
    $phaseMs=$clock.Elapsed.TotalMilliseconds
    $answer=Invoke-WispFast ps
    $duration=$clock.Elapsed.TotalMilliseconds
    if ($LASTEXITCODE -ne 0){throw 'Initial Fast request failed'}
    Set-LabIdentity
    $script:client=(Get-Module Wisp.Fast).SessionState.PSVariable.GetValue('FastClient')
    $script:daemon=Get-ProfileDaemon
 } else {
    $opts=@()
    if ($fastEdition){ $opts+='--fast-profile'; if($useFastVhd){$opts+='--fast-disk'} }
    $si=New-HostCall $daemonPath $opts
    $probe=Get-DockerProcess @('ps')
    $clock=[Diagnostics.Stopwatch]::StartNew()
    $script:daemon=[Diagnostics.Process]::Start($si)
    $script:opened=$true
    $script:daemonOut=$script:daemon.StandardOutput.ReadToEndAsync()
    $script:daemonErr=$script:daemon.StandardError.ReadToEndAsync()
    Wait-EnginePipe
    $phaseMs=$clock.Elapsed.TotalMilliseconds
    $answer=Invoke-DockerProcess $probe
    $duration=$clock.Elapsed.TotalMilliseconds
 }
 if (($answer -join ' ') -notmatch 'CONTAINER ID') {throw 'Expected ps header'}
 Assert-LabRegistration
 $script:startedAt=$started
 Write-Host "[$phase] $Edition start through ps $([math]::Round($duration,2)) ms. Existing VM process = $vm"
 [pscustomobject]@{phase=$phase;vm_present=$vm;module=$useModule;start_ms=$phaseMs;ready_ps_ms=$duration;utc=$started.ToString('o')} | Export-Csv -NoTypeInformation -Append (Join-Path $sessionFolder 'startup.csv')
}
function Stop-LabEngine {
 if(!$script:opened){return}
 $clock=[Diagnostics.Stopwatch]::StartNew()
 if($script:inModule){
   Stop-WispFast
 } elseif($null -ne $script:daemon -and !$script:daemon.HasExited) {
   $argsList=if($fastEdition){@('fast','profile-shutdown')}else{@('shutdown')}
   $null=Invoke-DockerProcess (New-HostCall $wispExe $argsList)
 }
 if($script:daemon -and !$script:daemon.WaitForExit(60000)) {throw 'Private daemon did not exit'}
 $elapsed=$clock.Elapsed.TotalMilliseconds
 if (!$script:inModule -and $script:daemon) {
    $errs=$script:daemonErr.GetAwaiter().GetResult()
    if($errs){Add-Content -LiteralPath (Join-Path $sessionFolder 'host-errors.txt') -Value $errs}
    if($script:daemon.ExitCode -ne 0){throw "Profile daemon exit $($script:daemon.ExitCode)"}
 }
 $script:opened=$false
 if ($script:daemon){$script:daemon.Dispose()}
 $script:daemon=$null
 $script:client=$null
 $giveUp=[datetime]::UtcNow.AddSeconds(35)
 while (@(Read-LabDistros -Running) -contains $guestName) {
   if([datetime]::UtcNow -gt $giveUp){throw 'Guest still running after daemon exit'}
   Start-Sleep -Milliseconds 150
 }
 [pscustomobject]@{stop_ms=$elapsed;through_unload_ms=$clock.Elapsed.TotalMilliseconds;utc=[datetime]::UtcNow.ToString('o')} | Export-Csv -NoTypeInformation -Append (Join-Path $sessionFolder 'shutdown.csv')
}
function Assert-Profile {
 $observed=Invoke-DockerProcess (Get-DockerProcess @('info','--format','{{.ServerVersion}} {{.DefaultRuntime}} {{.Driver}}'))
 if ($observed -cne "29.10.2 $DefaultRuntime overlay2"){throw "Wrong engine $observed"}
 $check=@'
set -eu
pid=$(pidof dockerd)
test -d /proc/$pid
test "$(readlink /proc/self/ns/net)" != "$(readlink /proc/$pid/ns/net)"
test "$(cat /sys/fs/cgroup/wisp/memory.max)" = 2147483648
cat /etc/wisp-release
grep 'firewall-backend' /etc/docker/daemon.json
tr '\0' '\n' < "/proc/$pid/environ" | grep '^DOCKER_BUILDKIT_RUNC_COMMAND=' || true
awk '$5=="/var/lib/docker" || $5=="/var/lib/containerd" {print "STORE",$0; if($0~/ - tmpfs /) exit 1}' "/proc/$pid/mountinfo"
dev=$(awk '$2=="/" && $3=="ext4"{print $1}' /proc/mounts)
test -n "$dev"
cat "/proc/fs/ext4/${dev##*/}/options"
if test -f "/proc/fs/ext4/${dev##*/}/fc_info"; then head -n 2 "/proc/fs/ext4/${dev##*/}/fc_info"; fi
'@
 $info=@(Invoke-LabGuest @('sh','-ec',$check.Replace("`r",'')))
 $info | Set-Content -LiteralPath (Join-Path $sessionFolder 'guest.txt')
 if ($info -notcontains "WISP_DISTRO_VERSION=$($idInfo.distro)" -or !($info -match ('firewall-backend.*'+$Firewall)) -or $info -notcontains 'data=ordered' -or $info -notcontains 'barrier'){throw "Check disk/guest/firewall $info"}
 if ($fastEdition) {
   $active=[bool]($info -match '^[1-9][0-9]* commits')
   $crunBuilder=$info -contains 'DOCKER_BUILDKIT_RUNC_COMMAND=/usr/local/bin/crun'
   if ($useFastVhd -ne $active -or ($DefaultRuntime -in @('crun','wisp-crun')) -ne $crunBuilder -or $info -notcontains 'WISP_FAST_PROFILE=1') {throw "Fast disk or BuildKit runtime check failed $info"}
 }
 $log=Get-ChildItem (Join-Path $profilePath 'data\logs') -File -Filter 'wispd*.log' | Select-String -SimpleMatch 'Docker API transport selected transport=hvsocket'
 if (!$log){throw 'Expected hvsocket'}
 $disk=@(Get-ChildItem -LiteralPath (Join-Path $profilePath 'data\distro') -Filter '*.vhdx')
 if ($disk.Count -ne 1) {throw 'Missing single owned guest disk'}
 Write-Host "Verified $observed with private network, $Firewall, ordered ext4 and 2GiB cap"
}
function Assert-ActualShim {
 $holder=Invoke-DockerProcess (Get-DockerProcess @('run','--rm','--network','none','--init','-d','--pull=never','alpine:latest','sleep','300'))
 if($holder -cnotmatch '^[a-f0-9]{64}$'){throw 'Missing runtime probe container'}
 $info=Invoke-DockerProcess (Get-DockerProcess @('inspect','--format','{{.HostConfig.Runtime}} {{.State.Pid}}',$holder))
 if ($info -cnotmatch ('^'+$DefaultRuntime+' ([0-9]+)$')) {throw "Wrong runtime $info"}
 $childPid=$Matches[1]
 $probe=@'
set -eu
p=$(awk '/^PPid:/ {print $2}' "/proc/$1/status")
readlink "/proc/$p/exe"
sha256sum "/proc/$p/exe"
'@
 $proof=Invoke-LabGuest @('sh','-ec',$probe.Replace("`r",''),'verify',$childPid)
 $proof | Set-Content -LiteralPath (Join-Path $sessionFolder 'shim.txt')
 if ($proof[0] -cnotmatch '^/usr/local/bin/containerd-shim-(runc|wisp|wisp-crun)-v2$'){throw "Unknown shim $proof"}
 $shimType=if ($DefaultRuntime -eq 'crun'){'runc'}else{$DefaultRuntime}
 $expected=((Get-Content -LiteralPath $manifest | Where-Object {$_ -match ('^/usr/local/bin/containerd-shim-'+$shimType+'-v2\s')}) -split ' ')[-1]
 if($proof[1].Split(' ')[0] -cne $expected){throw "Shim SHA mismatch $proof wanted $expected"}
 $null=Invoke-DockerProcess (Get-DockerProcess @('rm','-f',$holder))
 Confirm-Empty
 Write-Host "Running supervisor $($proof[0]) SHA256 $expected"
 $expected
}
$before=@(Read-LabDistros)
$preexisting=@(Get-Process wispd -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Id)
$lab=$labRoot
$out=$sessionFolder
. "$PSScriptRoot\measure.ps1"
$null=New-Item -ItemType Directory -Path $labRoot
try {
 if((Split-Path $sessionFolder -Leaf) -like 'local-*') {
   # Secondary control only. Put both host programs and all CLI/plugin code on the internal SSD.
   $dist=Join-Path $labRoot 'local'
   foreach($sub in @('bin','cli-plugins')){
     $null=[IO.Directory]::CreateDirectory((Join-Path $dist $sub))
   }
   foreach($name in @('docker.exe','wisp.exe','wispd.exe','docker-buildx.exe','docker-compose.exe')){
     $dest=if($name -in @('docker-buildx.exe','docker-compose.exe')){Join-Path $dist "cli-plugins\$name"}else{Join-Path $dist "bin\$name"}
     Copy-Item -LiteralPath $validation[$name] -Destination $dest -ErrorAction Stop
     if((Get-FileHash -LiteralPath $dest).Hash -ne $idInfo.files.$name){throw "Staged file mismatch $name"}
   }
   $clientBin=$dockerExe=Join-Path $dist 'bin\docker.exe'
   $daemonPath=Join-Path $dist 'bin\wispd.exe'
   $wispExe=Join-Path $dist 'bin\wisp.exe'
   $fast.Wisp=$wispExe
   $fast.Resources=$dist
 }
 if ($fastEdition) {
   Import-Module $modulePath -Force
 } else {
   Initialize-Legacy
 }
 Start-LabEngine 'new'
 Stop-LabEngine
 if($fastEdition){Add-Content -LiteralPath $configPath -Value "`n[resources]`nmemory_max = `"2GiB`"`n[engine]`nidle_timeout = `"0`"`ntransport = `"hvsocket`"`n"}
 Start-LabEngine 'reuse'
 Assert-Profile
 for ($i=1;$i -le $Reopens;$i++) {
    Stop-LabEngine
    Start-LabEngine "warm-$i"
 }
 $vhd=Get-ChildItem -LiteralPath (Join-Path $profilePath 'data\distro') -Filter '*.vhdx'
 $t0=[Diagnostics.Stopwatch]::StartNew()
 $imageId=Invoke-DockerProcess (Get-DockerProcess @('import',$fixture,'alpine:latest'))
 $imported=$t0.Elapsed.TotalMilliseconds
 if ($imageId -cnotmatch '^sha256:[0-9a-f]{64}$'){throw 'Unexpected Alpine image ID'}
 $t0.Restart()
 $message=Invoke-DockerProcess (Get-DockerProcess @('run','--rm','--pull=never','--network','none','alpine:latest','echo','hello'))
 $firstRunMs=$t0.Elapsed.TotalMilliseconds
 if ($message -cne 'hello'){throw 'Unexpected Alpine response'}
 $shimHash=Assert-ActualShim
 [pscustomobject]@{edition=$Edition;block=$Blocks;client=$pathType;runtime=$DefaultRuntime;firewall=$Firewall;bundle=$idInfo.files.'wisp-distro.tar.gz';cap=2147483648;disk_bytes=$vhd.Length;shim=$shimHash;profile_import_ms=$script:installMs;profile_setup_ms=$script:rootSetupMs;image_import_ms=$imported;first_run_ms=$firstRunMs;observations=$N} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $sessionFolder 'setup.json')
 foreach ($section in $blocksList) {
    Test-Resources
    & {
     $lab=Join-Path $labRoot $section
     $out=Join-Path $sessionFolder $section
     $null=New-Item -ItemType Directory -Path $out
     $null=New-Item -ItemType Directory -Path $lab
     $csv=Join-Path $out 'samples.csv'
     $round=0
     Write-Host "BEGIN $Edition $section $N"
     Save-Usage 'entry'
     Confirm-Empty
     switch ($section) {
       'api' {& python -B "$PSScriptRoot\api.py" $profilePath $out $N $DefaultRuntime; if ($LASTEXITCODE) {throw 'API checks failed'}}
       'resources' {
         $clientId=if ($script:client){$script:client.Id}else{0}
         & python -B "$PSScriptRoot\resource.py" $profilePath $out $DefaultRuntime $script:daemon.Id $clientId $dockerExe $Seconds
         if ($LASTEXITCODE){throw 'Resource collection failed'}
       }
       'probe' {Write-Host 'Probe only'}
       default {. (Join-Path $PSScriptRoot ($section+'.ps1'))}
     }
     Confirm-Empty
     Save-Usage 'exit'
     if(Test-Path -LiteralPath $csv) {
        $items=@(Import-Csv $csv)
        if (@($items | Where-Object {$_.error -or [double]$_.ms -le 0}).Count) {throw "Invalid timings $section"}
        Write-Host "END $Edition $section $($items.Count) timings checked"
     } else {Write-Host "END $Edition $section"}
     'Verified' | Set-Content -LiteralPath (Join-Path $out 'passed.txt')
    }
 }
 Confirm-Empty
 $vhd.Refresh()
 [pscustomobject]@{bytes=$vhd.Length;memory_events=@(Invoke-LabGuest @('cat','/sys/fs/cgroup/wisp/memory.events'))} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $sessionFolder 'after.json')
 Stop-LabEngine
 'Verified' | Set-Content -LiteralPath (Join-Path $sessionFolder 'passed.txt')
} catch {
 Write-Host "FAILED $($_.Exception.Message) $($_.ScriptStackTrace)"
 throw
} finally {
 try {Stop-LabEngine}
 finally {
   if (!$script:inModule -and $script:daemon -and !$script:daemon.HasExited -and $script:daemon.Path -eq $daemonPath -and $script:daemon.Id -notin $preexisting) {
      $script:daemon.Kill()
      $null=$script:daemon.WaitForExit(15000)
   }
   $logs=Join-Path $profilePath 'data\logs'
   if (Test-Path -LiteralPath $logs) {Get-ChildItem -LiteralPath $logs -File | Copy-Item -Destination $sessionFolder}
   if (Test-Path -LiteralPath $marker) {
      $owned=Get-LabName
      if (@(Read-LabDistros) -contains $owned) {
          Assert-LabRegistration
          & wsl.exe --unregister $owned
          if ($LASTEXITCODE -ne 0 -or @(Read-LabDistros) -contains $owned){throw 'Unregister failed'}
          Write-Host "Unregistered $owned"
      }
   }
   $actual=(Resolve-Path -LiteralPath $labRoot).Path
   if ((Split-Path $actual -Parent) -cne $temp -or (Split-Path $actual -Leaf) -cne "wisp-test-bench-$token" -or (Get-Item -LiteralPath $actual).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {throw 'Wrong temporary path'}
   Remove-Item -LiteralPath $actual -Recurse -Force
   Write-Host 'Removed only the temporary test home'
 }
}
