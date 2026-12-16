Confirm-Empty
$net='lab-requests'
$null=Invoke-Check @('network','create',$net)
. "$PSScriptRoot\service.ps1"
$null=Invoke-Check @('run','--name','lab-httpd','-d','--pull=never','--init','--network',$net,'--network-alias','server','alpine:latest','sh','-ec',$serve)
$body='test "$MSG" = hello && test "$(hostname)" = testbox && test "$PWD" = /bench'
$opt=@('run','--rm','--init','--pull=never','--env','MSG=hello','--label','tier=bench','--workdir','/bench','--hostname','testbox')
$query='wget -T 3 -qO- http://server:18181/ok && echo'
for ($round=0;$round -le $N;$round++) {
  Measure-Shell 'run-configured-none' ($opt+@('--network','none','alpine:latest','sh','-ec',($body+' && echo OK'))) '^OK$'
  Measure-Shell 'run-configured-http' ($opt+@('--network',$net,'alpine:latest','sh','-ec',($body+' && '+$query))) '^reply-18181$'
  if ((@(Invoke-Check @('ps','-a','--format','{{.Names}}')) -join '|') -cne 'lab-httpd'){throw 'Leftover app after request'}
}
$null=Invoke-Check @('rm','-f','lab-httpd')
$null=Invoke-Check @('network','rm',$net)
Confirm-Empty
