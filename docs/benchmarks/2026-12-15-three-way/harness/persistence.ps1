Save-Usage 'before-verify'
Confirm-Empty
if($Ram){throw 'Requires a persistent profile'}
$id=Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')
$stamp=[guid]::NewGuid().ToString('N')
$volume='persist-vol'
$store='persist-copy'
$network='private-net'
$owner=Get-LabName
$created=Invoke-Check @('volume','create','--name',$volume,'--label','org.cache=first','-d','local')
if($created -cne $volume) {throw 'Expected direct volume command'}
$netid=Invoke-Check @('network','create','--internal','--attachable','--driver','bridge','--label','org.test=store',$network)
if($netid -cnotmatch '^[a-f0-9]{64}$') {throw 'Expected direct private network ID'}
$settingsNet=Read-DockerJson @('network','inspect',$network)
if(!$settingsNet.Internal -or !$settingsNet.Attachable -or $settingsNet.Labels.'org.test' -cne 'store'){throw 'Private bridge settings changed'}
$default=Invoke-Check @('run','--rm','--pull=never','--network','none','--mount',"type=volume,src=$store,dst=/var",'alpine','sh','-ec','test -d /var/lib; echo populated')
if ($default -cne 'populated'){throw 'Expected Docker to populate /var'}
$write='test -z "$(ls -A /var)" && mkdir /var/keep && printf "%s\n" "$1" | dd of=/var/keep/value conv=fsync 2>/dev/null && cat /var/keep/value'
$result=Invoke-Check @('run','--rm','--pull=never','--network','none','-v',"${volume}:/var:nocopy",'alpine','sh','-ec',$write,'seed',$stamp)
if($result -cne $stamp){throw 'No-copy write failed'}
$cid=Invoke-Check @('create','--name','app','--init','--pull=never','--network',$network,'--network-alias','writer','--mount',"type=volume,source=$volume,destination=/cache,volume-subpath=keep,volume-nocopy,ro",'alpine','sleep','300')
if($cid -cnotmatch '^[a-f0-9]{64}$'){throw 'Expected direct named container'}
function Confirm-State([switch]$Sample) {
 if($owner -cne (Get-LabName)){throw 'Invalid profile identity'}
 if ((Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')) -cne $id){throw 'Image ID changed'}
 if ((Invoke-Check @('inspect','--format','{{.Id}}','app')) -cne $cid){throw 'Container ID changed'}
 if ((Invoke-Check @('network','inspect','--format','{{.Id}}',$network)) -cne $netid){throw 'Network ID changed'}
 $null=Invoke-Check @('start','app')
 $same=Invoke-Check @('exec','app','sh','-ec','if touch /cache/bad 2>/dev/null; then exit 19; fi; cat /cache/value')
 if ($same -cne $stamp){throw 'Failed volume readback'}
 $read=Invoke-Check @('run','--rm','--pull=never','--network',$network,'-v',"${volume}:/var:ro,nocopy",'alpine','sh','-ec','ping -c 1 -W 2 writer >/dev/null; cat /var/keep/value')
 if($read -cne $stamp){throw 'Short bind or network alias failed'}
 if ($Sample) {
   for($round=0;$round -le $N;$round++){
     $null=Measure-Call 'recover-list' @('ps') $cid.Substring(0,12)
     $null=Measure-Call 'recover-read' @('exec','app','cat','/cache/value') ('^'+$stamp+'$')
   }
 }
 $null=Invoke-Check @('stop','-t','1','app')
}
Confirm-State
Stop-LabEngine
Start-LabEngine 'recover'
Assert-Profile
Confirm-State -Sample
$other=Invoke-Check @('run','--pull=never','--name','peer','-d','alpine','sleep','300')
$null=Invoke-Check @('network','connect','--alias','store',$network,$other)
$probe=Invoke-Check @('run','--rm','--pull=never','--network',$network,'alpine','sh','-ec','ping -c 1 -W 2 store >/dev/null && echo alias')
if($probe -cne 'alias'){throw 'Alias over connect failed'}
$null=Invoke-Check @('network','disconnect',$network,$other)
$null=Invoke-Check @('rm','-f','peer')
$null=Invoke-Check @('rm','app')
$null=Invoke-Check @('network','rm',$network)
$null=Invoke-Check @('volume','rm',$volume)
$null=Invoke-Check @('volume','rm',$store)
Confirm-Empty
Save-Usage 'after-verify'
[pscustomobject]@{reopens=1;image_identity=1;network_identity=1;container_identity=1;read_only=1;volume_fsync=1;dns_alias=1;no_copy=1;copied=1} | Export-Csv -NoTypeInformation (Join-Path $out 'persisted.csv')
Write-Host 'Verified persistent image, Docker container, bridge and DNS aliases, local volume population, no-copy, read-only subpath, and a flushed file after engine restart'
