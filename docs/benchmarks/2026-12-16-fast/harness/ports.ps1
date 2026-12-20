Confirm-Empty
$net='lab-binding'
$null=Invoke-Check @('network','create',$net)
$binding='127.0.0.1:19032:8080/tcp'
. "$PSScriptRoot\service.ps1"
$serviceBody=$serve.Replace('18181','8080').Replace('18182 18183 18184','').Replace('reply-$port','$MSG')
$cmd=@('create','--name','lab-app','--init','--pull=never','--memory','192m','--publish',$binding,'-e','MSG=verified','--label','tier=bench','-w','/bench','-h','testbox','--network',$net,'alpine:latest','sh','-ec',$serviceBody)
for ($round=0;$round -le $N;$round++) {
  Measure-Shell 'create-published' $cmd '^[a-f0-9]{64}$'
  $id=(Invoke-Check @('start','lab-app'))
  if ($id -cne 'lab-app'){throw 'Service did not start'}
  $state=Read-DockerJson @('inspect','lab-app')
  $port=$state.HostConfig.PortBindings.'8080/tcp'
  if ($state.Config.Hostname -cne 'testbox' -or $state.Config.WorkingDir -cne '/bench' -or $state.Config.Labels.tier -cne 'bench' -or $state.Config.Env -cnotcontains 'MSG=verified' -or $state.HostConfig.Memory -ne 192MB -or $state.HostConfig.NetworkMode -cne $net -or $port.Count -ne 1 -or $port[0].HostIp -cne '127.0.0.1' -or $port[0].HostPort -cne '19032' -or !$state.State.Running){throw 'Wrong service configuration'}
  Measure-Shell 'port-lookup' @('port','lab-app','8080/tcp') '^127\.0\.0\.1:19032$'
  $response=Invoke-Check @('run','--rm','--pull=never','--network','host','alpine:latest','wget','-qO-','-T','3','http://127.0.0.1:19032/ok')
  if ($response -cne 'verified'){throw 'Published service unreachable'}
  $null=Invoke-Check @('stop','-t','2','lab-app')
  $null=Invoke-Check @('rm','lab-app')
  Confirm-Empty
}
$null=Invoke-Check @('network','rm',$net)
