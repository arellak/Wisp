. "$PSScriptRoot\service.ps1"
Start-TestService
$ip=Invoke-Check @('inspect','--format','{{.NetworkSettings.Networks.bridge.IPAddress}}','peer-server')
if ($ip -notmatch '^\d+\.\d+\.\d+\.\d+$' -or ![Net.IPAddress]::TryParse($ip,[ref]$null)){throw "No Docker bridge peer $ip"}
$h=@('run','--rm','--pull=never','alpine:latest','/bin/sh','-ec',"exec wget -qO- http://${ip}:$portBase/ok")
$e=@('run','--rm','--pull=never','alpine:latest','/bin/echo','OK')
$y=@('run','--rm','alpine','true')
$jobs=[object[]]::new(4)
foreach($k in 0..3){$p=$portBase+$k; $jobs[$k]=[string[]]@('run','--rm','--pull=never','alpine:latest','/bin/sh','-ec',"exec wget -qO- http://${ip}:$p/ok")}
$wanted=@('reply-18181','reply-18182','reply-18183','reply-18184')
for ($round=0;$round -le $N;$round++) {
 $null=Measure-Call 'docker-http' $h '^reply-18181$'
 $null=Measure-Call 'docker-echo' $e '^OK$'
 $null=Measure-Call 'docker-true' $y '^$'
 Measure-Group 'four-docker-http' $jobs $wanted 4
}
Confirm-TestService
$null=Invoke-Check @('rm','-f','peer-server')
Confirm-Empty
