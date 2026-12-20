if (!$resident -or $guestName -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$' -or $guestName -cne (Get-LabName)) {throw 'Expected isolated Fast profile'}
Assert-LabRegistration
Confirm-Empty
# Both command clients share this profile's live daemon. Keep payloads
# distinct per build. Reverse the client order every round.
$ctx=Join-Path $lab 'inputs'
$null=New-Item -ItemType Directory -Path $ctx
[IO.File]::WriteAllText((Join-Path $ctx 'Dockerfile'),"FROM alpine:latest`nCOPY data /data`nRUN sha256sum /data > /verified`n")
$buf=[byte[]]::new(16MB)
$targetTag='cross-client:local'
$clients=@{}
$diagnostic=@{}
$launchSettings=(Get-Module Wisp.Fast).SessionState.PSVariable.GetValue('FastProfile')
if (!$launchSettings -or $launchSettings.Env.WISP_HOME -cne $profilePath -or $launchSettings.Env.WISP_DOCKER_PIPE -cne ($guestName+'-docker')) {throw 'No private client session'}
function Submit-Archive([Diagnostics.Process]$process,[string]$context,[string]$which,[int]$index){
 $av=@('build-archive','--no-cache','--network','none',$targetTag,$context)
 $message=ConvertTo-Json -InputObject $av -Compress -EscapeHandling EscapeNonAscii
 $process.Refresh()
 $start=$process.TotalProcessorTime.TotalMilliseconds
 $watch=[Diagnostics.Stopwatch]::StartNew()
 $process.StandardInput.WriteLine($message)
 $process.StandardInput.Flush()
 $reader=$process.StandardOutput.ReadLineAsync()
 if (!$reader.Wait(60000)) {throw "Timeout reading $which"}
 $response=$reader.GetAwaiter().GetResult()
 $watch.Stop()
 if (!$response) {throw "No response from $which"}
 $process.Refresh()
 $reply=ConvertFrom-Json -InputObject $response -ErrorAction Stop
 if ($reply.launch -or $reply.code -ne 0 -or !$reply.stdout) {throw "Unexpected archive response from $which $response"}
 $id=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($reply.stdout)).Trim()
 if ($id -cnotmatch '^sha256:[0-9a-f]{64}$') {throw "Unexpected image $id"}
 $cpu=$process.TotalProcessorTime.TotalMilliseconds-$start
 [PSCustomObject]@{round=$round;position=$index;client=$which;cpu_ms=$cpu;elapsed_ms=$watch.Elapsed.TotalMilliseconds} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'cross.csv')
 Write-Time "archive-$which" $watch.Elapsed.TotalMilliseconds
 $id
}
try {
 foreach ($caller in @('before','after')) {
   $folder=if ($caller -eq 'before'){'before'}else{'round2'}
   $snapshot=Join-Path (Split-Path -Parent $PSScriptRoot) $folder
   $program=Join-Path $snapshot 'target\release\wisp.exe'
   $expected=(Get-Content -Raw (Join-Path $snapshot 'versions.json')|ConvertFrom-Json).fast.files.'wisp.exe'
   if ((Get-FileHash -LiteralPath $program).Hash -ne $expected) {throw "Snapshot mismatch $caller"}
   $si=New-HostCall $program @('fast','serve','--shell')
   foreach($kv in $launchSettings.Env.GetEnumerator()) {$si.Environment[$kv.Key]=$kv.Value}
   $si.RedirectStandardInput=$true
   $si.StandardInputEncoding=[Text.UTF8Encoding]::new($false)
   $si.StandardOutputEncoding=[Text.UTF8Encoding]::new($false)
   $clients[$caller]=[Diagnostics.Process]::Start($si)
   $diagnostic[$caller]=$clients[$caller].StandardError.ReadToEndAsync()
 }
 for ($round=0;$round -le $N;$round++) {
   $position=0
   foreach ($caller in @(if(($round+$Seed)%2){'before';'after'}else{'after';'before'})) {
     $position++
     [Random]::new(12041+$round*2+$position).NextBytes($buf)
     $payload=Join-Path $ctx 'data'
     [IO.File]::WriteAllBytes($payload,$buf)
     $hash=(Get-FileHash $payload).Hash.ToLowerInvariant()
     $tar=Join-Path $lab "source-$round-$position.tar"
     $f=[IO.File]::Open($tar,[IO.FileMode]::CreateNew)
     try {
        $w=[System.Formats.Tar.TarWriter]::new($f,[System.Formats.Tar.TarEntryFormat]::Ustar,$true)
        try {foreach ($leaf in @('Dockerfile','data')) {$w.WriteEntry([IO.Path]::Combine($ctx,$leaf),$leaf)}}finally{$w.Dispose()}
     }finally{$f.Dispose()}
     $produced=Submit-Archive $clients[$caller] $tar $caller $position
     if ((Invoke-Check @('inspect','--format','{{.Id}}',$targetTag)) -cne $produced) {throw 'Archive ID mismatch'}
     $probe=Invoke-Check @('run','--rm','--network','none',$targetTag,'sh','-ec','sha256sum -c /verified >/dev/null; cat /verified')
     if ($probe -cne ($hash+'  /data')) {throw 'Archive integrity failure'}
     Confirm-Empty
   }
   if ($round%3 -eq 0){Save-Usage "archive-$round";Write-Host "Verified both uploads in pair $round/$N"}
 }
} finally {
 foreach ($caller in $clients.Keys) {
  $proc=$clients[$caller]
  try {
   if (!$proc.HasExited) { $proc.StandardInput.Close();if(!$proc.WaitForExit(6000)){$proc.Kill($true);$null=$proc.WaitForExit(5000)} }
   if ($diagnostic.ContainsKey($caller) -and $diagnostic[$caller].IsCompleted) {
    $diagnostic[$caller].GetAwaiter().GetResult()|Set-Content (Join-Path $out "stderr-$caller.log")
   }
  }finally{$proc.Dispose()}
 }
}
