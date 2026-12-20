if(!$resident){throw 'Needs resident shell'}
$ctx=Join-Path $lab 'build'
$null=New-Item -ItemType Directory -Path $ctx
$df=Join-Path $ctx 'Dockerfile'
[IO.File]::WriteAllText($df,"FROM alpine:latest`nCOPY data /data`nRUN sha256sum /data > /verified`n")
$size=16MB
$data=Join-Path $ctx 'data'
$tag='local-upload:latest'
$buf=[byte[]]::new($size)
$priorProgress=$env:BUILDKIT_PROGRESS
$env:BUILDKIT_PROGRESS=$null
try {
for ($round=0;$round -le $N;$round++) {
 [Random]::new(47+$round).NextBytes($buf)
 [IO.File]::WriteAllBytes($data,$buf)
 $hash=(Get-FileHash $data).Hash.ToLowerInvariant()
 $tar=Join-Path $lab "context-$round.tar"
 $f=[IO.File]::Open($tar,[IO.FileMode]::CreateNew)
 try {
  $w=[System.Formats.Tar.TarWriter]::new($f,[System.Formats.Tar.TarEntryFormat]::Ustar,$true)
  try {$w.WriteEntry($df,'Dockerfile');$w.WriteEntry($data,'data')}finally{$w.Dispose()}
 } finally {$f.Dispose()}
 $av=@('build-archive','--no-cache','--network','none',$tag,$tar)
 $answer=Measure-Call 'upload-build-16m' $av '^sha256:[0-9a-f]{64}$'
 if ((Invoke-Check @('inspect','--format','{{.Id}}',$tag)) -cne $answer) {throw 'Upload export mismatch'}
 $reply=Invoke-Check @('run','--rm','--network','none',$tag,'sh','-ec','sha256sum -c /verified >/dev/null; cat /verified')
 if ($reply -cne ($hash+'  /data')) {throw 'Failed upload integrity check'}
 $secondTag='local-upload:shell'
 $work='directory-build-16m'
 Measure-Shell $work @('build','--no-cache','-q','-t',$secondTag,'--network','none',$ctx) '^sha256:[0-9a-f]{64}$'
 $exported=Invoke-Check @('inspect','--format','{{.Id}}',$secondTag)
 [PSCustomObject]@{key="$round/$work";expected=$exported}|Export-Csv -NoTypeInformation -Append (Join-Path $out 'tags.csv')
 $reply=Invoke-Check @('run','--rm','--network','none',$secondTag,'sh','-ec','sha256sum -c /verified >/dev/null; cat /verified')
 if ($reply -cne ($hash+'  /data')) {throw 'Directory upload integrity error'}
 Confirm-Empty
}
}finally{$env:BUILDKIT_PROGRESS=$priorProgress}
