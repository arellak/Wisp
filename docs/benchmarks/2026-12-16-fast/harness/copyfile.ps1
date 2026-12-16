if(!$resident){throw 'Only Fast'}
$ctx=Join-Path $lab 'ordinary copy'
$null=New-Item -ItemType Directory -Path $ctx
$df=Join-Path $ctx 'Dockerfile'
$payload=Join-Path $ctx 'payload.bin'
$recipe=@'
FROM alpine:latest
COPY payload.bin /payload
RUN stat -c '%a %u %g %s %Y %y' /payload > /during
'@
[IO.File]::WriteAllText($df,$recipe.Replace("`r","")+"`n")
$priorProgress=$env:BUILDKIT_PROGRESS
$env:BUILDKIT_PROGRESS=$null
$inspect='cat /during && stat -c ''%a %u %g %s %Y %y'' /payload && sha256sum /payload'
$buf=[byte[]]::new(32768)
try {
 for ($round=0;$round -le $N;$round++) {
  [Random]::new(911+$round).NextBytes($buf)
  [IO.File]::WriteAllBytes($payload,$buf)
  $hash=(Get-FileHash $payload).Hash.ToLowerInvariant()
  [IO.File]::SetLastWriteTimeUtc($payload,[DateTime]::new(2024,1,2,3,4,5,[DateTimeKind]::Utc).AddTicks(1234567+7*$round))
  if ($round%2) {[IO.File]::SetAttributes($payload,[IO.FileAttributes]::ReadOnly)}
  try {
    foreach($kind in @('reference','ordinary')){
      $tag="copy-$kind`:latest"
      $av=@('build','--no-cache','--network','none','-q','-t',$tag,$ctx)
      if($kind -ceq 'reference'){$av=@('forward')+$av}
      Measure-Shell "copy-$kind" $av '^sha256:[0-9a-f]{64}$'
      $exported=Invoke-Check @('inspect','--format','{{.Id}}',$tag)
      [PSCustomObject]@{key="$round/copy-$kind";expected=$exported}|Export-Csv -NoTypeInformation -Append (Join-Path $out 'tags.csv')
      $content=@(Invoke-Check @('run','--rm','--network','none',$tag,'sh','-ec',$inspect))
      if ($content.Count -ne 3 -or $content[2] -cne "$hash  /payload"){throw 'Wrong copied payload'}
      [PSCustomObject]@{round=$round;kind=$kind;during=$content[0];after=$content[1];digest=$content[2]}|Export-Csv -NoTypeInformation -Append (Join-Path $out 'metadata.csv')
      if ($kind -eq 'reference') {$expected=$content}
      elseif (($content -join '|') -cne ($expected -join '|')){throw "COPY mismatch $content / $expected"}
    }
  }finally{ [IO.File]::SetAttributes($payload,[IO.FileAttributes]::Normal)}
 }
}finally{$env:BUILDKIT_PROGRESS=$priorProgress}
