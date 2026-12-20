. "$PSScriptRoot\service.ps1"
function Record-Compilers([string]$stage) {
 $workers=@(Get-Process -Name cargo,rustc,link,cl -ErrorAction SilentlyContinue)
 [pscustomobject]@{series=$pathType;round=$round;stage=$stage;utc=[datetime]::UtcNow.ToString('o');compiler_processes=$workers.Count} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'compilers.csv')
}
Save-Usage 'empty'
Start-TestService
$ip=Invoke-Check @('inspect','--format','{{.NetworkSettings.Networks.bridge.IPAddress}}','peer-server')
if ($ip -notmatch '^\d+\.\d+\.\d+\.\d+$' -or ![Net.IPAddress]::TryParse($ip,[ref]$null)){throw "No Docker bridge peer $ip"}
$clock=[Diagnostics.Stopwatch]::StartNew()
$digest=Get-TestDigest
$clock.Stop()
Write-Time 'cold-prepare' $clock.Elapsed.TotalMilliseconds
Read-TestState 'initial' 0
$engineHttp=@('run','--rm','--pull=never','alpine:latest','/bin/sh','-ec',"exec wget -qO- http://${ip}:$portBase/ok")
$engineEcho=@('run','--rm','--pull=never','alpine:latest','/bin/echo','OK')
$echoExpected='^OK$'
$httpExpected='^reply-18181$'
$plainTrue=@('/bin/true')
$commands=[ordered]@{}
$commands['task-offline-echo']=@(Get-TestRequest 'offline' $portBase $simple)
$commands['task-offline-true']=@(Get-TestRequest 'offline' $portBase $plainTrue)
foreach ($kind in $allKinds) {
 $commands["task-$kind-http"]=@(Get-TestRequest $kind $portBase $web)
 $commands["task-$kind-echo"]=@(Get-TestRequest $kind $portBase $simple)
}
foreach($kind in @('local','bridge')) {
 $commands["task-$kind-true"]=@(Get-TestRequest $kind $portBase $plainTrue)
 $commands["task-$kind-tag-http"]=@(Get-TestRequest $kind $portBase $web $true)
}
$commands['docker-http']=$engineHttp
$commands['docker-echo']=$engineEcho
$commands['docker-true']=@('run','--rm','alpine','true')
$jobs=[ordered]@{}
foreach($kind in @('local','bridge')){
 $jobs[$kind]=[object[]]::new(4)
 foreach($k in 0..3){$jobs[$kind][$k]=[string[]]@(Get-TestRequest $kind ($portBase+$k) $web)}
}
$expected=[string[]]@('reply-18181','reply-18182','reply-18183','reply-18184')
$pathType='fast'
$round=-3
foreach($kind in @('local','bridge')) {
 $null=Measure-Call "first-$kind-http" (Get-TestRequest $kind $portBase $web) $httpExpected
}
Read-TestState 'full' 3
Save-Usage 'before-serial'
$seed=73266+$Seed
$rng=[Random]::new($seed)
$names=[string[]]@($commands.Keys)
for ($round=-1;$round -le $N;$round++) {
 Record-Compilers 'start'
 $rng.Shuffle[string]($names)
 foreach($key in $names){
    $expect=if($key.EndsWith('http')){$httpExpected}elseif($key.EndsWith('echo')){$echoExpected}else{''}
    $actual=Measure-Call $key $commands[$key] $expect
    if($key.EndsWith('true') -and $actual){throw "Unexpected true output $actual"}
 }
 Record-Compilers 'end'
 if ($round%10 -eq 0) {Write-Host "Serial round $round of $N"}
}
Save-Usage 'after-serial'
Read-TestState 'after-serial' 3
$pathType='fast'
Save-Usage 'before-parallel'
for($round=-1;$round -le $N;$round++){
 Record-Compilers 'start'
 $order=if (($round%2) -eq 0) {@('local','bridge')} else {@('bridge','local')}
 foreach($kind in $order) {Measure-Group "four-$kind-http" $jobs[$kind] $expected 4}
 Record-Compilers 'end'
 if ($round%10 -eq 0) {Write-Host "Parallel round $round of $N"}
}
Save-Usage 'after-parallel'
Read-TestState 'after-parallel' 3
Confirm-TestService
$null=Invoke-Check @('task','prune')
Read-TestState 'drained' 0
$null=Invoke-Check @('rm','-f','peer-server')
Confirm-Empty
Save-Usage 'finished'
Show-Latest 'end-to-end'
'Verified' | Set-Content -LiteralPath (Join-Path $out 'passed.txt')
