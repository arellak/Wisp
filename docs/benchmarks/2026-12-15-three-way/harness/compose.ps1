Save-Usage 'before-compose'
$manifest=Join-Path $lab 'compose.yaml'
[IO.File]::WriteAllText($manifest,@'
services:
  writer:
    image: alpine:latest
    init: true
    command: ["sleep","300"]
    volumes: [store:/share]
  reader:
    image: alpine:latest
    init: true
    command: ["sleep","300"]
    volumes: [store:/share:ro]
  worker:
    image: alpine:latest
    init: true
    command: ["sleep","300"]
volumes:
  store: {}
'@)
$common=@('compose','-p','abstack','-f',$manifest)
if ($resident) {
$plugin=(Get-Item .\dist\cli-plugins\docker-compose.exe).FullName
$plans=@(
 ,($common+@('up','--detach','--pull','never','--wait'))
 ,($common+@('exec','-T','reader','cat','/share/message'))
 ,($common+@('down','--volumes','--timeout','3'))
 ,(@('forward')+$common+@('config'))
 ,($common+@('logs'))
)
$offers=@(foreach($av in $plans) {
 $reply=& (Get-Module Wisp.Fast) {param([string[]]$Words) Send-WispFastRequest -Argv $Words} $av
 if (!$reply.fallback -or $reply.launch.program -cne $dockerExe -or $reply.launch.host -cne $endpoint) {throw 'Expected the validated private Docker plan'}
 $selected=$reply.launch.compose_plugin
 $wanted=[bool]$Updated -and $av[0] -eq 'compose' -and $av[-1] -ne 'logs'
 if ($wanted -and $selected -cne $plugin) {throw "Expected Compose plugin for $av, got $selected"}
 if (!$wanted -and $selected) {throw 'Incorrect plugin selection'}
 [pscustomobject]@{verb=$av[0];op=$av[5];compose_plugin=if ($selected){'docker-compose.exe'}else{'docker.exe'}}
})
$offers | Export-Csv -NoTypeInformation (Join-Path $out 'plans.csv')

}
function Invoke-ComposeClient([string[]]$av) {
 Invoke-DockerProcess (Get-DockerProcess ($common+$av))
}

for ($round=0;$round -le $N;$round++) {
    Measure-Shell 'compose-up' ($common+@('up','--detach','--pull','never','--wait'))
    $ids=@(Invoke-ComposeClient @('ps','-q'))
    if ($ids.Count -ne 3) {throw 'Expected three services'}
    foreach ($ident in $ids) {
        if ((Invoke-Check @('inspect','--format','{{.HostConfig.Runtime}}',$ident)) -ne $DefaultRuntime) {throw 'Service runtime mismatch'}
    }
    $null=Invoke-ComposeClient @('exec','-T','writer','sh','-ec','echo verified >/share/message')
    Measure-Shell 'compose-exec' ($common+@('exec','-T','reader','cat','/share/message')) '^verified$'
    $dns=Invoke-ComposeClient @('exec','-T','worker','ping','-c','1','-W','2','reader')
    if (($dns -join ' ') -notmatch 'reader') {throw 'DNS did not resolve'}
    Measure-Shell 'compose-down' ($common+@('down','--volumes','--timeout','3'))
    Confirm-Empty
    if (Invoke-Check @('volume','ls','-q')) {throw 'Volume still exists'}
 Write-Host "Compose verified $round/$N"
 Save-Usage "compose-$round"
}
Save-Usage 'after-compose'
Show-Latest 'compose'
