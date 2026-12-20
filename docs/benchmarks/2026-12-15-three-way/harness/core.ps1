Save-Usage 'initial'
Confirm-Empty
$version=Invoke-DockerProcess (Get-DockerProcess @('version','--format','{{.Client.Version}} {{.Server.Version}}'))
if ($version -ne '29.10.2 29.10.2') {throw "Wrong Docker $version"}
Write-Host "Docker version $version"
$imageHash=Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')
if ($imageHash -cnotmatch '^sha256:[0-9a-f]{64}$') {throw 'No local image'}
$queries=@(
 @{Key='ps';Av=@('ps');Match='CONTAINER ID'},
 @{Key='images';Av=@('image','ls');Match='alpine'},
 @{Key='networks';Av=@('network','ls');Match='bridge'},
 @{Key='volumes';Av=@('volume','ls');Match='VOLUME NAME'},
 @{Key='image-inspect';Av=@('inspect','alpine:latest');Match=$imageHash}
)
for ($round=-1;$round -le $N;$round++) {
 $order=@($pathType)
 foreach ($pathType in $order) {
  $si=New-HostCall $wispExe @('status','--json')
  $wt=[Diagnostics.Stopwatch]::StartNew()
  $status=Invoke-DockerProcess $si
  $wt.Stop()
  if ((($status -join ' ')|ConvertFrom-Json).engine.status -cne 'running'){throw 'Incorrect host status'}
  Write-Time 'wisp-status' $wt.Elapsed.TotalMilliseconds
  for ($j=0;$j -lt $queries.Count;$j++) {
    $q=$queries[($j+$round+$queries.Count)%$queries.Count]
    $null=Measure-Call $q.Key $q.Av $q.Match
  }
  if ($pathType -eq 'docker') {$null=Measure-Call 'version' @('--version') '29\.10\.2'}
 }
 if ($round%8 -eq 0) {Write-Host "Query pairs $round/$N"}
}
Save-Usage 'queries'
Show-Latest 'queries'
$rt=$DefaultRuntime
for ($round=-1;$round -le $N;$round++) {
 $order=@($pathType)
 foreach ($pathType in $order) {
  $cid=Measure-Call 'create' @('create','--network','none','--init','alpine:latest','sleep','60') '^[0-9a-f]{64}$'
  $null=Measure-Call 'start' @('start',$cid) $cid.Substring(0,12)
  $null=Measure-Call 'exec-echo' @('exec',$cid,'echo','OK') '^OK$'
  $null=Measure-Call 'inspect-runtime' @('inspect','--format','{{.HostConfig.Runtime}}',$cid) "^$rt$"
  $null=Measure-Call 'stop' @('stop','-t','2',$cid) $cid.Substring(0,12)
  $ec=Invoke-Check @('inspect','--format','{{.State.ExitCode}}',$cid)
  if ($ec -notin @('0','143')) {throw "Stop abnormal $ec"}
  $null=Measure-Call 'rm' @('rm',$cid) $cid.Substring(0,12)
  $null=Measure-Call 'run-none' @('run','--rm','--pull=never','--network','none','alpine:latest','echo','OK') '^OK$'
  $null=Measure-Call 'run-bridge' @('run','--rm','--pull=never','alpine:latest','echo','OK') '^OK$'
  Confirm-Empty
 }
 if ($round%4 -eq 0) {Write-Host "Lifecycle pairs $round/$N";Save-Usage "lifecycle-$round"}
}
Save-Usage 'lifecycle'
Show-Latest 'lifecycle'
for ($round=-2;$round -le $N;$round++) {
 $order=@($pathType)
 foreach ($pathType in $order) {
  $layouts=if (($round+400)%4 -lt 2) {@('bridge','none')}else{@('none','bridge')}
  foreach ($layout in $layouts) {
    $av=if ($layout -eq 'bridge') {@('run','--rm','alpine','true')}else{@('run','--rm','--network','none','alpine','true')}
    $null=Measure-Call "true-$layout" $av '^$'
  }
 }
 Confirm-Empty
 if ($round%8 -eq 0) {Write-Host "Network pairs $round/$N";Save-Usage "network-$round"}
}
$holderName=$guestName+'-holder'
$holderId=Invoke-Check @('run','-d','--name',$holderName,'alpine','sleep','600')
if ((Invoke-Check @('exec',$holderName,'echo','OK')) -ne 'OK') {throw 'Holder unavailable'}
for ($round=-1;$round -le $N;$round++) {
 $order=@($pathType)
 foreach ($pathType in $order) { $null=Measure-Call 'exec-true' @('exec',$holderName,'true') '^$' }
}
$null=Invoke-Check @('rm','-f',$holderId)
Confirm-Empty
Save-Usage 'exec-true'
Show-Latest 'core'
