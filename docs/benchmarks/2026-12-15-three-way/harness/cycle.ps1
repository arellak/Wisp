Save-Usage 'before-verify'
Confirm-Empty
$image=Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')
if ($image -cnotmatch '^sha256:[0-9a-f]{64}$') {throw 'Expected image'}

$original=Get-LabName
function Prepare-Root([string]$work) {
 $got=Measure-Call $work @('task','prepare','alpine:latest') ('^'+$image+'$')
 $slot=Invoke-LabGuest @('sh','-ec','cd /var/lib/wisp-fast-v1; test ! -e images-v1.json; ls -1 images')
 if ($slot -isnot [string] -or $slot -cnotmatch '^wf-[0-9a-f]{32}$') {throw "Expected one clean slot $slot"}
 $result=Measure-Call 'run-prepared' @('task','run','--prepared',$image,'--','sh','-ec','test ! -e /probe; test ! -e /tmp/private; echo dirty >/tmp/private; echo verified') '^verified$'
 if ($result -cne 'verified') {throw 'Bad prepared root'}
 $slot
}
function Reject-Prepared {
 $result=Invoke-WispFast task run --prepared $image -- echo stale
if ($global:LASTEXITCODE -ne 125 -or $result) {throw 'Unexpected stale preparation result across restart'}
}
function Read-Checkpoint {
 $doc=Invoke-LabGuest @('sh','-ec','cd /var/lib/wisp-fast-v1; test -z "$(ls -A jobs)" && test -z "$(ls -A oci)" && test ! -e images-v1.tmp && test ! -e pending-export.json; if test -f images-v1.json; then cat images-v1.json; fi')
 if($Updated) {
   $data=($doc -join '') | ConvertFrom-Json
   if($data.images.Count -ne 1 -or $data.images[0].image -cne $image -or $data.images[0].root -cne $prev) {throw "Invalid checkpoint $doc"}
 } elseif ($doc) {throw 'Old build unexpectedly retained a checkpoint'}
}
$round=0
$prev=Prepare-Root 'first-preparation'
for($round=0;$round -le $N;$round++) {
 Stop-LabEngine
 Start-LabEngine 'reopen'
 if ((Get-LabName) -cne $original) {throw 'Identity changed'}
 if ($round -eq 0) {Reject-Prepared}
 Read-Checkpoint
 $active=Prepare-Root 'prepare-after-restart'
 if (($active -ceq $prev) -ne [bool]$Updated) {throw "Unexpected cache reuse $prev -> $active"}
 $prev=$active
 Confirm-Empty
 if($round%5 -eq 0) {Save-Usage "reopen-$round"}
}

$null=Invoke-Check @('task','prune')
Confirm-Empty
Save-Usage 'after-reopen'
Show-Latest 'reopen'
'Verified' | Set-Content -LiteralPath (Join-Path $out 'passed.txt')
