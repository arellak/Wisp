# Repeat just the nine CLI regressions. All fixture work is outside Measure-Call.
if ($Edition -notin @('stock','fast') -or $pathType -ne 'docker') {throw 'Expected stock or Fast Docker CLI'}
$pattern='^[a-f0-9]{64}$'
$ref=Invoke-Check @('inspect','--format','{{.Id}}','alpine:latest')
if ($ref -cnotmatch '^sha256:[a-f0-9]{64}$') {throw 'Missing Alpine'}
if (Invoke-Check @('volume','ls','-q')) {throw 'Expected an empty volume list'}
$reads=@(
 @{Key='ps';Av=@('ps');Match='CONTAINER ID'},
 @{Key='images';Av=@('image','ls');Match='alpine'},
 @{Key='volumes';Av=@('volume','ls');Match='VOLUME NAME'},
 @{Key='image-inspect';Av=@('inspect','alpine:latest');Match=$ref}
)
for ($round=0;$round -le $N;$round++) {
 for ($j=0;$j -lt $reads.Count;$j++) {
   $q=$reads[($j+$round)%$reads.Count]
   $null=Measure-Call $q.Key $q.Av $q.Match
 }
}
Save-Usage 'after-list'

# A foreground true leaves one exited container. Its cidfile avoids an extra list call.
for ($round=0;$round -le $N;$round++) {
 $file=Join-Path $lab "repeat-$round.cid"
 $null=Invoke-Check @('run','--cidfile',$file,'--pull=never','--network','none','--init','alpine:latest','true')
 $cid=(Get-Content -Raw -LiteralPath $file).Trim()
 if ($cid -cnotmatch $pattern) {throw 'Invalid exited container ID'}
 $null=Measure-Call 'rm' @('rm',$cid) "^$cid$"
}
Confirm-Empty
Save-Usage 'after-rm'

$ids=[Collections.Generic.List[string]]::new()
$vol=Invoke-Check @('volume','create','ab-files')
if ($vol -cne 'ab-files') {throw 'Invalid service volume'}
try {
 foreach ($k in 0..4) {
   $arguments=@('run','--pull=never','-d','--init','--memory','192m','--network','none')
   if ($k -eq 0) {$arguments+=@('--volume','ab-files:/bench')}
   $id=Invoke-Check ($arguments+@('alpine:latest','sleep','1800'))
   if ($id -cnotmatch $pattern -or $ids.Contains($id)) {throw 'Invalid holder'}
   $ids.Add($id)
 }
 $first=$ids[0]
 for ($round=0;$round -le $N;$round++) {
   $listing=@(Measure-Call 'five-ps' @('ps') 'CONTAINER ID')
   $body=$listing -join ' '
   if ($listing.Count -ne 6 -or $body -match 'Paused') {throw 'Expected five running services'}
   foreach ($id in $ids) {
     if (!$body.Contains($id.Substring(0,12))) {throw 'Missing holder'}
   }
   if ((Invoke-Check @('pause',$first)) -cne $first) {throw 'Pause failed'}
   $null=Measure-Call 'unpause' @('unpause',$first) "^$first$"
 }
 if ((Invoke-Check @('inspect','--format','{{.State.Status}}',$first)) -cne 'running') {throw 'Unpause failed'}
} finally {
 if ($ids.Count) {$null=Invoke-Check (@('rm','-f')+$ids.ToArray())}
 $null=Invoke-Check @('volume','rm',$vol)
}
Confirm-Empty
Save-Usage 'after-five'

$holder=Invoke-Check @('run','--name','app','-d','--pull=never','--init','alpine:latest','sleep','900')
if ($holder -cnotmatch $pattern) {throw 'Missing bridge holder'}
try {
 for ($round=0;$round -le $N;$round++) {
   $name="probe-$round"
   $net=Measure-Call 'network-create' @('network','create',$name) $pattern
   try {
     $info=Read-DockerJson @('network','inspect',$name)
     if ($info.Id -cne $net -or $info.Name -cne $name -or $info.Driver -cne 'bridge') {throw 'Bad bridge'}
   } finally {
     $null=Invoke-Check @('network','rm',$net)
   }
   $anonymous=Measure-Call 'volume-create-anonymous' @('volume','create') $pattern
   if ((Invoke-Check @('volume','rm',$anonymous)) -cne $anonymous) {throw 'Unexpected anonymous volume'}
 }
} finally {
 $null=Invoke-Check @('rm','-f',$holder)
}
if (Invoke-Check @('volume','ls','-q')) {throw 'Unexpected volume remaining'}
if (Invoke-Check @('network','ls','-q','--filter','name=^probe-')) {throw 'Unexpected bridge remaining'}
Confirm-Empty
