Save-Usage 'warm'
Confirm-Empty
for ($round=0;$round -le $N;$round++) {
 $null=Invoke-Check @('task','prune')
 $null=Measure-Call 'task-cold' @('task','run','alpine','--','/bin/echo','OK') '^OK$'
 $null=Invoke-Check @('task','prune')
 $digest=Measure-Call 'task-prepare' @('task','prepare','alpine') '^sha256:[0-9a-f]{64}$'
}
Save-Usage 'after-cold'
for ($round=-2;$round -le $N;$round++) {
 foreach ($choice in $(if ($round%2) {@('prepared','tag')}else{@('tag','prepared')})) {
   if ($choice -eq 'prepared') {$av=@('task','run','--prepared',$digest,'--','/bin/echo','OK')}
   else {$av=@('task','run','alpine','--','/bin/echo','OK')}
   $null=Measure-Call "task-$choice" $av '^OK$'
 }
 if ($round%16 -eq 0) {Write-Host "Single task $round/$N"}
}
$org=Invoke-Check @('task','prepare','--slots','4','alpine')
if ($org -ne $digest) {throw 'Identity changed'}
$jobs=@(foreach ($k in 0..3) { ,@('task','run','--prepared',$digest,'--','/bin/echo',"$k") })
for ($round=-1;$round -le $N;$round++) {
 Measure-Group 'task-4' $jobs @('0','1','2','3') 4
}
$null=Invoke-Check @('task','prune')
Confirm-Empty
Save-Usage 'after-tasks'
Show-Latest 'tasks'
