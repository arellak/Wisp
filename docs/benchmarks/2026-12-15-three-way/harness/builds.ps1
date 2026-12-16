Save-Usage 'before-build'
$ctx=Join-Path $lab 'build'
$null=New-Item -ItemType Directory -Path $ctx
$df=Join-Path $ctx 'Dockerfile'
[IO.File]::WriteAllText($df,"FROM alpine`nRUN echo one > /one`nRUN echo two > /two`nRUN echo three > /three`n")
function Measure-Archive([string]$work,[string]$tag,[string[]]$files,[string[]]$opts) {
 $tar=Join-Path $lab "context-$work-$round.tar"
 $av=@('build-archive')+$opts+@($tag,$tar)
 $timer=[Diagnostics.Stopwatch]::StartNew()
 try {
  $f=[IO.File]::Open($tar,[IO.FileMode]::CreateNew)
  try {
   $w=[System.Formats.Tar.TarWriter]::new($f,[System.Formats.Tar.TarEntryFormat]::Ustar,$true)
   try {foreach ($leaf in $files) {$w.WriteEntry([IO.Path]::Combine($ctx,$leaf),$leaf)}} finally {$w.Dispose()}
  } finally {$f.Dispose()}
  $tarMs=$timer.Elapsed.TotalMilliseconds
  $answer=Invoke-WispFast @av
  $timer.Stop()
  if ($global:LASTEXITCODE -ne 0 -or $answer -cnotmatch '^sha256:[0-9a-f]{64}$') {throw "Archive failed $global:LASTEXITCODE $answer"}
  if ((Invoke-Check @('inspect','--format','{{.Id}}',$tag)) -cne $answer) {throw 'Image export mismatch'}
  Write-Time $work $timer.Elapsed.TotalMilliseconds
  Write-Time ($work+'-tar') $tarMs
 } catch {Write-Time $work $timer.Elapsed.TotalMilliseconds 0 $_.Exception.Message;throw}
}
for ($round=0;$round -le $N;$round++) {
 $order=@($pathType)
 foreach ($pathType in $order) {
  $tag=$guestName+'-'+$pathType+':latest'
  if ($pathType -eq 'fast') {Measure-Archive 'build-3' $tag @('Dockerfile') @('--no-cache')}
  else {$null=Measure-Call 'build-3' @('buildx','build','--load','--no-cache','-q','-t',$tag,$ctx) 'sha256:'}
  $res=Invoke-Check @('run','--rm',$tag,'cat','/one','/two','/three')
  if (($res -join '|') -cne 'one|two|three') {throw "Wrong build result $res"}
 }
 Confirm-Empty
 Write-Host "3-step build paired $round/$N"
}
Save-Usage 'after-build'
Show-Latest 'build-3'
$tag='ab-nonet:latest'
for ($round=0;$round -le $N;$round++) {
 if ($pathType -eq 'fast') {Measure-Archive 'build-3-offline' $tag @('Dockerfile') @('--no-cache','--network','none')}
 else {$null=Measure-Call 'build-3-offline' @('buildx','build','--load','--no-cache','--network','none','-q','-t',$tag,$ctx) 'sha256:'}
 $res=Invoke-Check @('run','--rm','--network','none',$tag,'cat','/one','/two','/three')
 if (($res -join '|') -cne 'one|two|three') {throw "Wrong build result $res"}
 Confirm-Empty
}
Save-Usage 'after-build'
Show-Latest 'build-3-offline'
