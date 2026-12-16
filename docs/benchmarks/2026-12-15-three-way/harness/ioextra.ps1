Save-Usage 'before-bridge'
function Save-Disk ([string]$stage) {
 $script=@'
set -eu
dev=$(awk '$2=="/" && $3=="ext4" {print $1}' /proc/mounts)
cat /sys/class/block/${dev##*/}/stat
head -n1 /proc/fs/jbd2/${dev##*/}-8/info || true
'@
 $stats=Invoke-LabGuest @('sh','-ec',$script.Replace("`r",""))
 $vals=$stats[0].Trim() -split '\s+'
 [pscustomobject]@{series=$pathType;round=$round;stage=$stage;write=$vals[4];ms=$vals[7];io=$vals[9];discard=$vals[11];discardms=$vals[14];flush=$vals[15];flushms=$vals[16];journal=$stats[1]} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'devices.csv')
}
Save-Disk 'bridge-start'
for ($round=-1;$round -le $N;$round++) {
  $cid=Measure-Call 'create-bridge' @('create','--init','alpine:latest','sleep','60') '^[0-9a-f]{64}$'
  $null=Measure-Call 'start-bridge' @('start',$cid) $cid.Substring(0,12)
  $state=Read-DockerJson @('inspect',$cid)
  if(!$state.State.Running -or !$state.NetworkSettings.Networks.bridge.IPAddress){throw 'Expected active bridge endpoint'}
  $null=Measure-Call 'stop-bridge' @('stop','-t','2',$cid) $cid.Substring(0,12)
  $state=Read-DockerJson @('inspect',$cid)
  if($state.State.Running -or $state.State.ExitCode -notin @(143,0) -or $state.NetworkSettings.Networks.bridge.IPAddress){throw 'Expected stopped container and no address'}
  $null=Measure-Call 'rm-bridge' @('rm',$cid) $cid.Substring(0,12)
  Confirm-Empty
}
Save-Disk 'bridge-stop'
Save-Usage 'after-bridge'
$volume='measure-writes'
$null=Invoke-Check @('volume','create',$volume)
$holderId=Invoke-Check @('run','--rm','--init','-d','--network','none','--pull=never','-v',($volume+':/data'),'alpine:latest','sleep','360')
if($holderId -cnotmatch '^[a-f0-9]{64}$'){throw 'Expected container'}
$body='i=0; while [ "$i" -lt 24 ]; do i=$((i+1)); printf "%s-%s" "$1" "$i" | dd bs=128 of="/data/log$i" conv=fsync 2>/dev/null; done; printf "%s" "$i"'
$read='i=0; while [ "$i" -lt 24 ]; do i=$((i+1)); test "$(cat /data/log$i)" = "$1-$i"; done; echo verified'
Save-Usage 'before-writes'
Save-Disk 'begin-writes'
for ($round=-1;$round -le $N;$round++) {
  $nonce=[Guid]::NewGuid().ToString('N')
  $null=Measure-Call 'volume-fsync-24' @('exec',$holderId,'sh','-ec',$body,'data',$nonce) '^24$'
  if((Invoke-Check @('exec',$holderId,'sh','-ec',$read,'data',$nonce)) -cne 'verified'){throw 'Bad writes'}
}
Save-Disk 'end-writes'
Save-Usage 'after-writes'
$null=Invoke-Check @('stop','-t','2',$holderId)
$deadline=[DateTime]::UtcNow.AddSeconds(5)
while ((Invoke-Check @('ps','-a','-q')) -and [DateTime]::UtcNow -lt $deadline) {Start-Sleep -Milliseconds 50}
Confirm-Empty
$final=Invoke-Check @('run','--rm','--network','none','--pull=never','-v',($volume+':/data:ro'),'alpine:latest','sh','-ec',$read,'data',$nonce)
if($final -cne 'verified'){throw 'Missing committed series after removal'}
$null=Invoke-Check @('volume','rm',$volume)
Confirm-Empty
Show-Latest 'persistent comparison'
