Confirm-Empty
$net='lab-members'
$networkId=Invoke-Check @('network','create',$net)
$appId=Invoke-Check @('run','--name','lab-member','-d','--pull=never','--init','alpine:latest','sleep','600')
if ($appId -cnotmatch '^[a-f0-9]{64}$' -or $networkId -cnotmatch '^[a-f0-9]{64}$'){throw 'Bad network fixture identities'}
@{net=$networkId;app=$appId}|ConvertTo-Json|Set-Content (Join-Path $out 'objects.json')
for ($round=0;$round -le $N;$round++) {
  $null=Invoke-Check @('network','connect','--alias','by-alias',$net,'lab-member')
  Measure-Shell 'network-members' @('network','inspect','--verbose',$net) $appId
  Measure-Shell 'network-disconnect-force' @('network','disconnect','--force',$net,'lab-member')
  $remaining=Read-DockerJson @('network','inspect',$net)
  if ($remaining.Containers.$appId){throw 'Stale endpoint'}
}
$null=Invoke-Check @('rm','-f','lab-member')
$null=Invoke-Check @('network','rm',$net)
Confirm-Empty
