Save-Usage 'before-operations'
Confirm-Empty
$idPattern='^[a-f0-9]{64}$'
$null=Invoke-Check @('run','--name','app','-d','--pull=never','--init','alpine:latest','sleep','900')
$ns=(Invoke-Check @('exec','app','readlink','/proc/self/ns/net'))
if ($ns -cnotmatch '^net:\[\d+\]$'){throw "Unexpected network $ns"}
for ($round=0;$round -le $N;$round++) {
 $net="probe-$round"
 $vol="store-$round"
 Measure-Shell 'network-create' @('network','create',$net) $idPattern
 $network=Read-DockerJson @('network','inspect',$net)
 if ($network.Name -cne $net -or $network.Driver -cne 'bridge' -or $network.Id -cnotmatch $idPattern){throw 'Bad bridge'}
 Measure-Shell 'network-connect' @('network','connect',$net,'app')
 $joined=Read-DockerJson @('inspect','app')
 if ($joined.NetworkSettings.Networks.$net.NetworkID -cne $network.Id -or !$joined.NetworkSettings.Networks.$net.IPAddress){throw 'Wrong network attachment'}
 $null=Invoke-Check @('run','--name','peer','-d','--pull=never','--network',$network.Id,'alpine:latest','sleep','60')
 $reply=Invoke-Check @('exec','peer','ping','-c','1','-W','2','app')
 if (($reply -join ' ') -notmatch '1 packets received|1 received'){throw "DNS failed: $reply"}
 $null=Invoke-Check @('rm','-f','peer')
 Measure-Shell 'network-disconnect' @('network','disconnect',$net,'app')
 $released=Read-DockerJson @('inspect','app')
 if ($null -ne $released.NetworkSettings.Networks.$net){throw 'Stale network attachment'}
 Measure-Shell 'network-container-create' @('create','--name','named-probe','--pull=never','--network',$net,'alpine:latest','true') $idPattern
 $mode=Invoke-Check @('inspect','--format','{{.HostConfig.NetworkMode}}','named-probe')
 if ($mode -cne $net) {throw "Network name lost $mode"}
 $null=Invoke-Check @('rm','named-probe')
 Measure-Shell 'network-rm' @('network','rm',$net) "^$net`$"
 if(@(Invoke-Check @('network','ls','--format','{{.Name}}')) -contains $net){throw 'Network remained after removal'}
 Measure-Shell 'run-container-network' @('run','--rm','--network','container:app','--pull=never','alpine:latest','readlink','/proc/self/ns/net') ('^'+[regex]::Escape($ns)+'$')
 Measure-Shell 'volume-create-local' @('volume','create','--driver','local','--label','org.wisp.fixture=probe',$vol) "^$vol`$"
 $detailsVolume=Read-DockerJson @('volume','inspect',$vol)
 if ($detailsVolume.Name -cne $vol -or $detailsVolume.Labels.'org.wisp.fixture' -cne 'probe' -or $detailsVolume.Driver -cne 'local') {throw 'Expected local volume labels'}
 Measure-Shell 'volume-container-create' @('create','--name','disk-probe','--pull=never','--network','none','--mount',"type=volume,source=$vol,target=/usr/share,volume-nocopy",'alpine:latest','true') $idPattern
 $info=Read-DockerJson @('inspect','disk-probe')
 if ($info.Mounts[0].Name -cne $vol -or !$info.HostConfig.Mounts[0].VolumeOptions.NoCopy) {throw 'Missing no-copy mount'}
 $null=Invoke-Check @('rm','disk-probe')
 $null=Invoke-Check @('volume','rm',$vol)
 Measure-Shell 'volume-create-anonymous' @('volume','create') $idPattern
 $anon=@(Invoke-Check @('volume','ls','-q'))
 if ($anon.Count -ne 1 -or $anon[0] -cnotmatch $idPattern){throw "Expected generated ID $anon"}
 $null=Invoke-Check @('volume','rm',$anon[0])
 if ($round%5 -eq 0){Save-Usage "operations-$round"}
}
$null=Invoke-Check @('rm','-f','app')
Confirm-Empty
if(Invoke-Check @('volume','ls','-q')) {throw 'Leaked volume'}
Save-Usage 'after-operations'
Show-Latest 'client'
