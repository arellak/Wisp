if (!$resident){throw 'Needs resident shell'}
Confirm-Empty
$ctx=Join-Path $lab 'ordinary build'
$null=New-Item -ItemType Directory -Path $ctx
[IO.File]::WriteAllText((Join-Path $ctx 'Dockerfile'),"FROM alpine:latest`nRUN echo one > /one`nRUN echo two > /two`nRUN echo three > /three`n")
$priorProgress=$env:BUILDKIT_PROGRESS
$env:BUILDKIT_PROGRESS=$null
Push-Location -LiteralPath $ctx
try {
 if ([Environment]::GetEnvironmentVariables().Keys -match '^(BUILDKIT_|BUILDX_|DOCKER_)'){throw 'Unexpected Docker overrides'}
 for ($round=0;$round -le $N;$round++) {
   foreach ($network in @('default','none')) {
     $tag="simple-build-$network`:latest"
     $cmd=@('build','--no-cache','-q','-t',$tag)
     if ($network -ceq 'none') {$cmd+=@('--network','none','--load',$ctx)}
     else {$cmd+='.'}
     $work="directory-$network"
     Measure-Shell $work $cmd '^sha256:[0-9a-f]{64}$'
     $exported=Invoke-Check @('inspect','--format','{{.Id}}',$tag)
     if ($exported -cnotmatch '^sha256:[0-9a-f]{64}$'){throw "Missing tag $tag"}
     [PSCustomObject]@{key="$round/$work";expected=$exported}|Export-Csv -NoTypeInformation -Append (Join-Path $out 'tags.csv')
     $result=Invoke-Check @('run','--rm','--network','none',$tag,'cat','/one','/two','/three')
     if (($result -join '|') -cne 'one|two|three'){throw 'Bad three-step directory build'}
     Confirm-Empty
   }
   if ($round%5 -eq 0){Save-Usage "normal-$round"}
 }
} finally {
 Pop-Location
 [Environment]::SetEnvironmentVariable('BUILDKIT_PROGRESS',$priorProgress,'Process')
}
