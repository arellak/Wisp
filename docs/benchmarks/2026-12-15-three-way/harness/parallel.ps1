Save-Usage 'before-4'
$holderId=Invoke-Check @('run','-d','--network','none','alpine:latest','sleep','1800')
if ((Invoke-Check @('inspect','--format','{{.HostConfig.Runtime}}',$holderId)) -ne $DefaultRuntime) {throw 'Wrong runtime'}
$ecmd=@(foreach($k in 0..3){,@('exec',$holderId,'echo',"$k")})
$rcmd=@(foreach($k in 0..3){,@('run','--rm','--pull=never','--network','none','alpine:latest','echo',"$k")})
$bcmd=@(foreach($k in 0..3){,@('run','--rm','alpine','true')})
$numbers=@('0','1','2','3')
for ($round=0;$round -le $N;$round++) {
 $order=if ($round%2) {@('exec','run')}else{@('run','exec')}
 foreach ($which in $order) {
  if ($which -eq 'exec') {Measure-Group 'parallel-exec' $ecmd $numbers 4}
  else {Measure-Group 'parallel-run' $rcmd $numbers 4}
 }
 Measure-Group 'parallel-bridge' $bcmd @('','','','') 4
 $left=@(Invoke-Check @('ps','-a','-q'))
 if ($left.Count -ne 1 -or $left[0] -ne $holderId.Substring(0,12)) {throw "Extra container or missing holder $left"}
 if ($round%4 -eq 0) {Write-Host "4-way sample $round/$N";Save-Usage "after-4-$round"}
}
$null=Invoke-Check @('rm','-f',$holderId)
Confirm-Empty
Show-Latest 'parallel'
