# Whole PowerShell scripts on a ready engine. Time command setup, checks and output handling together.
function Invoke-SequenceStep([string[]]$av,[string]$expect) {
  if($resident) {
    $reply=Invoke-WispFast @av
    if($global:LASTEXITCODE -ne 0){throw "Workflow failed in $($av[0])"}
  } else {
    $reply=Invoke-DockerProcess (Get-DockerProcess $av)
  }
  $body=$reply -join "`n"
  if ($body -cnotmatch $expect) {throw "Workflow output failed validation in $($av[0])"}
  $body
}
$ref=Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')
if($ref -cnotmatch '^sha256:[a-f0-9]{64}$'){throw 'Missing input image'}
$checks=@('inventory','session-none','session-bridge')
for ($round=0;$round -le $N;$round++) {
  for($j=0;$j -lt $checks.Count;$j++) {
    $work=$checks[($round+$j+$Seed)%$checks.Count]
    $token=[guid]::NewGuid().ToString('N')
    $watch=[Diagnostics.Stopwatch]::StartNew()
    if($work -eq 'inventory') {
      $null=Invoke-SequenceStep @('ps') 'CONTAINER ID'
      $null=Invoke-SequenceStep @('image','ls') 'alpine'
      $null=Invoke-SequenceStep @('network','ls') 'bridge'
      $null=Invoke-SequenceStep @('volume','ls') 'VOLUME NAME'
      $null=Invoke-SequenceStep @('inspect','alpine:latest') $ref
    } else {
      $request=@('create','--init')
      if($work -eq 'session-none'){$request+=@('--network','none')}
      $id=Invoke-SequenceStep ($request+@('alpine:latest','sleep','60')) '^[0-9a-f]{64}$'
      $shortId=$id.Substring(0,12)
      $null=Invoke-SequenceStep @('start',$id) $shortId
      $null=Invoke-SequenceStep @('inspect','--format','{{.HostConfig.Runtime}}',$id) "^$DefaultRuntime$"
      $null=Invoke-SequenceStep @('exec',$id,'sh','-ec','printf %s "$1" > /tmp/probe; echo saved','check',$token) '^saved$'
      $null=Invoke-SequenceStep @('exec',$id,'cat','/tmp/probe') "^$token$"
      $null=Invoke-SequenceStep @('exec',$id,'sh','-ec','rm /tmp/probe; test ! -e /tmp/probe; echo cleaned') '^cleaned$'
      $null=Invoke-SequenceStep @('stop','-t','2',$id) $shortId
      $null=Invoke-SequenceStep @('inspect','--format','{{.State.ExitCode}}',$id) '^(0|143)$'
      $null=Invoke-SequenceStep @('rm',$id) $shortId
    }
    $watch.Stop()
    Write-Time $work $watch.Elapsed.TotalMilliseconds
    Confirm-Empty
  }
  if($round % 3 -eq 0){Save-Usage "after-$round"; Write-Host "Workflow round $round/$N complete"}
}
