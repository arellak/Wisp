# An entire scripted setup to removal, on the same PowerShell session.
if (!$resident){throw 'Use the resident shell'}
Confirm-Empty
$net='cycle-net'
$null=Invoke-Check @('network','create',$net)
for ($round=0;$round -le $N;$round++) {
  foreach($network in @(if(($round+$Seed)%2){'none';$net}else{$net;'none'})) {
    $published=$network -ceq $net
    $work=if($published){'session-published'}else{'session-configured'}
    $name='cycle-app'
    $token=[Guid]::NewGuid().ToString('N')
    $key="$round/$work"
    [Console]::WriteLine("@@start $key")
    $watch=[Diagnostics.Stopwatch]::StartNew()
    $create=@('create','--name',$name,'--init','--pull=never','-m','192m','--network',$network,'-e',"VALUE=$token",'--label','environment=trial','--workdir','/work','--hostname','web')
    if ($published){$create+=@('--publish','127.0.0.1:19032:8080/tcp')}
    $jobs=@(
      ,($create+@('alpine:latest','sleep','60'))
      ,@('start',$name)
      ,@('exec',$name,'sh','-ec','test "$(hostname)" = web; test "$PWD" = /work; test "$(cat /sys/fs/cgroup/memory.max)" = 201326592; echo "$VALUE" > saved; cat saved')
      if($published){,@('port',$name,'8080/tcp')}
      ,@('stop','-t','2',$name)
      ,@('rm',$name)
    )
    foreach($av in $jobs) {
      $response=Invoke-WispFast @av
      if ($global:LASTEXITCODE -ne 0){throw "Session failed in $($av[0])"}
      if ($null -ne $response){foreach($line in $response){[Console]::WriteLine($line)}}
    }
    $watch.Stop()
    [Console]::WriteLine("@@end $key")
    $pattern='^[0-9a-f]{64}\ncycle-app\n'+$token+'\n'
    if ($published){$pattern+='127\.0\.0\.1:19032\n'}
    [PSCustomObject]@{key=$key;expected=($pattern+'cycle-app\ncycle-app$');returned_in_shell='mixed'}|Export-Csv -NoTypeInformation -Append (Join-Path $out 'checks.csv')
    Write-Time $work $watch.Elapsed.TotalMilliseconds
    Confirm-Empty
  }
}
$null=Invoke-Check @('network','rm',$net)
