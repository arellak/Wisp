Save-Usage 'before-build'
$ctx=Join-Path $lab 'build'
$null=New-Item -ItemType Directory -Path $ctx
$df=Join-Path $ctx 'Dockerfile'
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
$pl=Join-Path $ctx 'payload'
$tag="abapp:local"
for ($round=0;$round -le $N;$round++) {
  $size=if ($round) {67108864} else {1048576}
  $content=@"
FROM alpine:latest
RUN echo content-$round && head -c $size /dev/urandom > /blob && sha256sum /blob > /blob.sha256
RUN echo check-$round && gzip -1 -c /blob | wc -c > /blob.gz.size
COPY payload /payload
RUN sha256sum /payload >/payload.sha256
"@
  [IO.File]::WriteAllText($df,$content.Replace("`r","")+"`n")
  [IO.File]::WriteAllText($pl,'v1')
  foreach ($kind in @('miss','hit','edit')) {
     $expected='v1'
     if ($kind -eq 'edit') {$expected='v2';[IO.File]::WriteAllText($pl,$expected)}
     if ($pathType -eq 'fast') {Measure-Archive "layers-$kind" $tag @('Dockerfile','payload') @('--network','none')}
     else {$null=Measure-Call "layers-$kind" @('buildx','build','--load','--pull=false','--network','none','-q','-t',$tag,$ctx) 'sha256:'}
     $reply=Invoke-Check @('run','--rm','--pull=never','--network','none',$tag,'sh','-ec','sha256sum -c /blob.sha256 >/dev/null; sha256sum -c /payload.sha256 >/dev/null; stat -c %s /blob; cat /payload; cat /blob.sha256')
     if ($reply.Count -ne 2 -or [int]$reply[0] -ne $size -or $reply[1] -cnotmatch ('^'+$expected+'([0-9a-f]{64})\s+/blob$')) {throw "Invalid cached build result $reply"}
     $nowDigest=$Matches[1]
     if ($kind -eq 'miss') {
        if ($nowDigest -ceq $blobDigest) {throw 'Cache miss reused old contents'}
        $blobDigest=$nowDigest
     } elseif ($nowDigest -cne $blobDigest) {throw 'Cached layer not reused'}
  }
  Confirm-Empty
  Write-Host "Verified fresh random layer and cached reuse $round/$N"
  Save-Usage "build-$round"
  $reply=Invoke-LabGuest @('sh','-ec','pid=$(pidof dockerd); stat -f -c "%a %S %b" "/proc/$pid/root/var/lib/docker"')
  $cols=$reply.Trim() -split '\s+'
  $free=[long]$cols[0]*[long]$cols[1]/1024
  [pscustomobject]@{round=$round;free_kib=$free;total_kib=([long]$cols[2]*[long]$cols[1]/1024)} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'space.csv')
  Write-Host "Docker store free MiB $([math]::Round($free/1024,1))"
  if ($Ram -ne 0 -and $free -lt (220*1024) -and $round -lt $N) {
    Write-Host 'Ending this batch before risking a full Docker store'
    break
  }
}
Show-Latest 'layers'
