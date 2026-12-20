Save-Usage 'before-5'
$null=Invoke-Check @('volume','create','ab-files')
$ids=@(foreach($k in 0..4) {
 $av=@('run','--pull=never','-d','--init','--memory','192m','--network','none')
 if ($k -eq 0) {$av+=@('--volume','ab-files:/bench')}
 Invoke-DockerProcess (Get-DockerProcess ($av+@('alpine:latest','sleep','1800')))
})
if ($ids.Count -ne 5 -or @($ids | Where-Object {$_ -cnotmatch '^[0-9a-f]{64}$'}).Count -ne 0) {throw "Invalid service IDs $ids"}
$cid=$ids[0]
function Get-CurrentState {
 $s=Invoke-Check @('inspect','--format','{{.State.Status}} {{.State.StartedAt}} {{.HostConfig.Runtime}}',$cid)
 $s.Split(' ')
}
$body=@'
set -eu
read a rest < /proc/uptime
d=$(dd if=/dev/zero bs=1M count=192 2>/dev/null | sha256sum)
read b rest < /proc/uptime
echo "$a $b $d"
test -d /bench
test ! -e /bench/f0
payload=$(printf '%4096s' x)
test "${#payload}" = 4096
read a rest < /proc/uptime
i=0
while test "$i" -lt 1024; do
    printf '%s' "$payload" > "/bench/f$i"
    i=$((i+1))
done
d=$(cat /bench/f* | sha256sum)
read b rest < /proc/uptime
echo "$a $b $d"
rm -f /bench/f*
'@
$body=$body.Replace("`r","")
$hashes=python -c "import hashlib;z=hashlib.sha256();[z.update(bytes(1048576)) for _ in range(192)];print(z.hexdigest());print(hashlib.sha256((4095*b' '+b'x')*1024).hexdigest())"
if ($hashes.Count -ne 2) {throw 'Expected two reference checksums'}
Save-Usage 'five'
for ($round=0;$round -le $N;$round++) {
 $p=Measure-Call 'five-ps' @('ps') 'CONTAINER ID'
 $s=Measure-Call 'five-stats' @('stats','--no-stream','--format','{{.ID}} {{.MemUsage}}') ' / '
 if ($s.Count -ne 5) {throw "Wrong stats $s"}
 foreach ($ident in $ids) {
   $short=$ident.Substring(0,12)
   if (($p -join ' ') -notmatch $short -or ($s -join ' ') -notmatch $short) {throw "Missing $short in stats or ps"}
 }
 $state=Get-CurrentState
 if ($state[0] -ne 'running' -or $state[2] -ne $DefaultRuntime) {throw "Initial state $state"}
 $null=Measure-Call 'pause' @('pause',$cid) $cid.Substring(0,12)
 if ((Get-CurrentState)[0] -ne 'paused') {throw 'Not paused'}
 $null=Measure-Call 'unpause' @('unpause',$cid) $cid.Substring(0,12)
 if ((Get-CurrentState)[0] -ne 'running') {throw 'Not resumed'}
 $null=Measure-Call 'restart' @('restart','-t','2',$cid) $cid.Substring(0,12)
 $after=Get-CurrentState
 if ($after[0] -ne 'running' -or $after[1] -eq $state[1] -or $after[2] -ne $DefaultRuntime) {throw "Restart failed $after"}
 if ($round -le $N) {
    $times=Measure-Call 'exec-work' @('exec',$cid,'sh','-ec',$body) $hashes[0]
    if ($times.Count -ne 2 -or $times[1] -cnotmatch $hashes[1]) {throw "Digest failure $times"}
    for ($k=0;$k -lt 2;$k++) {
      $fields=$times[$k].Split(' ')
      if ($fields[2] -ne $hashes[$k] -or [double]$fields[1] -le [double]$fields[0]) {throw 'Wrong guest body'}
      Write-Time @('body-hash','body-files')[$k] (([double]$fields[1]-[double]$fields[0])*1000)
    }
 }
 if ($round%4 -eq 0) {Write-Host "Service cycle $round/$N";Save-Usage "services-$round"}
}
foreach ($ident in $ids) {$null=Invoke-Check @('rm','-f',$ident)}
$null=Invoke-Check @('volume','rm','ab-files')
Confirm-Empty
Save-Usage 'after-5'
Show-Latest 'services'
