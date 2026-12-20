# Windows-only transport control. No engine, no Docker, no WSL or internet.
[CmdletBinding()]
param([Parameter(Mandatory)][ValidatePattern('^[a-z0-9-]+$')][string]$Label,
 [int]$Rounds=24,
 [ValidateSet('round2','round3','kit')][string]$After='round2')
$ErrorActionPreference='Stop'
$root=(Get-Item (Join-Path $PSScriptRoot '..\..')).FullName
$temp=(Get-Item -LiteralPath ([IO.Path]::GetTempPath())).FullName.TrimEnd('\')
$token=[Guid]::NewGuid().ToString('N')
$distro="wisp-test-fast-$token"
$pipeName="$distro-docker"
$homePath=Join-Path $temp "wisp-test-upload-$token"
$dest=Join-Path (Join-Path $PSScriptRoot 'results') $Label
if ((Test-Path -LiteralPath $homePath) -or (Test-Path -LiteralPath $dest)) {throw 'Expected fresh test directories'}
$null=New-Item -ItemType Directory -Path $dest
$null=New-Item -ItemType Directory -Path $homePath
$resources=Join-Path $root 'dist'
$clients=@{}
$diagnostic=@{}
try {
 foreach ($dir in 'config','docker') { $null=New-Item -ItemType Directory -Path (Join-Path $homePath $dir) }
 $profile=@{id=$token;root=$homePath;resources=$resources;runtime='wisp-crun';firewall='nftables';egress=$false}
 $profile|ConvertTo-Json|Set-Content (Join-Path $homePath 'fast-profile.json') -Encoding utf8
 @{cliPluginsExtraDirs=@((Join-Path $resources 'cli-plugins'))}|ConvertTo-Json|Set-Content (Join-Path $homePath 'docker/config.json') -Encoding utf8
 [IO.File]::WriteAllText((Join-Path $homePath 'config/config.toml'),'')
 [IO.File]::WriteAllText((Join-Path $homePath 'fixture.tar.gz'),'fixture')
 $envMap=@{WISP_HOME=$homePath;WISP_DISTRO=$distro;WISP_IPC_ENDPOINT=($distro+'-control');WISP_DOCKER_PIPE=$pipeName
   WISP_DISTRO_BUNDLE=(Join-Path $homePath 'fixture.tar.gz');WISP_RESOURCES=$resources;DOCKER_CONFIG=(Join-Path $homePath 'docker')
   WISP_FAST_DISK='0';WISP_FAST_EGRESS='0';WISP_FAST_EPHEMERAL_MIB='0'}
 foreach ($caller in @('before','after')) {
   $folder=if ($caller -eq 'before'){'before'}else{$After}
   $base=Join-Path $PSScriptRoot $folder
   $program=if ($folder -eq 'kit'){Join-Path $base 'bin\wisp.exe'}else{Join-Path $base 'target\release\wisp.exe'}
   $expected=(Get-Content -Raw (Join-Path $base 'versions.json')|ConvertFrom-Json).fast.files.'wisp.exe'
   if ((Get-FileHash -LiteralPath $program).Hash -ne $expected) {throw "Snapshot mismatch $caller"}
   $si=[Diagnostics.ProcessStartInfo]::new()
   $si.FileName=$program
   $si.CreateNoWindow=$true
   $si.UseShellExecute=$false
   foreach ($key in @($si.Environment.Keys)) {if ($key -match '^(WISP|DOCKER|BUILD(KIT|X))_'){$null=$si.Environment.Remove($key)}}
   foreach ($kv in $envMap.GetEnumerator()) {$si.Environment[$kv.Key]=$kv.Value}
   foreach ($word in 'fast','serve','--shell'){$si.ArgumentList.Add($word)}
   $si.RedirectStandardInput=$si.RedirectStandardOutput=$si.RedirectStandardError=$true
   $si.StandardInputEncoding=$si.StandardOutputEncoding=[Text.UTF8Encoding]::new($false)
   $clients[$caller]=[Diagnostics.Process]::Start($si)
   $diagnostic[$caller]=$clients[$caller].StandardError.ReadToEndAsync()
 }
 $raw=Join-Path $homePath 'payload'
 $tar=Join-Path $homePath 'source.tar'
 $buf=[byte[]]::new(16MB)
 [Random]::new(217).NextBytes($buf)
 [IO.File]::WriteAllBytes($raw,$buf)
 $file=[IO.File]::Open($tar,[IO.FileMode]::CreateNew)
 try {
   $w=[System.Formats.Tar.TarWriter]::new($file,[System.Formats.Tar.TarEntryFormat]::Ustar,$true)
   try {$w.WriteEntry($raw,'payload')}finally{$w.Dispose()}
 }finally{$file.Dispose()}
 $original=(Get-FileHash -LiteralPath $tar).Hash
 $len=[int](Get-Item -LiteralPath $tar).Length
 $receive=[byte[]]::new($len+8192)
 $image='sha256:'+'1'*64
 $body='{"id":"moby.image.id","aux":{"ID":"'+$image+'"}}'+"`n"
 $response=[Text.Encoding]::ASCII.GetBytes("HTTP/1.1 200 OK`r`nContent-Length: $($body.Length)`r`nConnection: close`r`n`r`n"+$body)
 $line=ConvertTo-Json -InputObject @('build-archive','--no-cache','--network','none','transport:local',$tar) -Compress -EscapeHandling EscapeNonAscii
 $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User
 $security=[IO.Pipes.PipeSecurity]::new()
 $security.SetOwner($sid)
 $security.SetAccessRuleProtection($true,$false)
 $security.AddAccessRule([IO.Pipes.PipeAccessRule]::new([Security.Principal.SecurityIdentifier]::new('S-1-5-2'),[IO.Pipes.PipeAccessRights]::FullControl,[Security.AccessControl.AccessControlType]::Deny))
 $security.AddAccessRule([IO.Pipes.PipeAccessRule]::new($sid,[IO.Pipes.PipeAccessRights]::FullControl,[Security.AccessControl.AccessControlType]::Allow))
 for ($trial=-1;$trial -le $Rounds;$trial++) {
   foreach ($caller in @(if ($trial%2) {'before';'after'} else {'after';'before'})) {
     $proc=$clients[$caller]
     $pipe=[IO.Pipes.NamedPipeServerStreamAcl]::Create($pipeName,[IO.Pipes.PipeDirection]::InOut,1,[IO.Pipes.PipeTransmissionMode]::Byte,[IO.Pipes.PipeOptions]::Asynchronous,65536,65536,$security,[IO.HandleInheritability]::None,[IO.Pipes.PipeAccessRights]0)
     if (![IO.Pipes.PipesAclExtensions]::GetAccessControl($pipe).GetOwner([Security.Principal.SecurityIdentifier]).Equals($sid)) {throw 'Expected current user pipe owner'}
     try {
       $waiting=$pipe.WaitForConnectionAsync()
       if ($proc.HasExited) {throw "Exited $caller $($diagnostic[$caller].GetAwaiter().GetResult())"}
       $proc.Refresh()
       $start=$proc.TotalProcessorTime.TotalMilliseconds
       $t=[Diagnostics.Stopwatch]::StartNew()
       $proc.StandardInput.WriteLine($line)
       $proc.StandardInput.Flush()
       $reply=$proc.StandardOutput.ReadLineAsync()
       if (!$waiting.Wait(8000)) {throw "No connection from $caller. $($(if($reply.IsCompleted){$reply.GetAwaiter().GetResult()}))"}
       $head=-1
       $offset=0
       do {
         $chunk=$pipe.ReadAsync($receive,$offset,(8192-$offset))
         if (!$chunk.Wait(8000) -or $chunk.Result -eq 0) {
            $err='No reply'
            if ($reply.Wait(1000)){
              $r=ConvertFrom-Json -InputObject ($reply.GetAwaiter().GetResult())
              $err=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($r.stderr))
            }
            throw "Truncated headers from $caller. $err"
         }
         $offset+=$chunk.Result
         $text=[Text.Encoding]::ASCII.GetString($receive,0,$offset)
         $head=$text.IndexOf("`r`n`r`n",[StringComparison]::Ordinal)
       } while($head -lt 0 -and $offset -lt 8192)
       if ($head -lt 0) {throw 'Invalid HTTP header'}
       $text=$text.Substring(0,$head)
       $head+=4
       if ($text -notmatch '^POST /v1.52/build\?version=2&t=transport:local&nocache=1&networkmode=none HTTP/1.1' -or $text -notmatch "(?im)^content-length:\s*$len\s*$") {throw "Unexpected HTTP request $text"}
       $rest=$pipe.ReadExactlyAsync($receive,$offset,($len+$head-$offset),[Threading.CancellationToken]::None).AsTask()
       if (!$rest.Wait(12000)){throw 'Truncated body'}
       $drained=$t.Elapsed.TotalMilliseconds
       $pipe.Write($response,0,$response.Length)
       $pipe.Flush()
       if (!$reply.Wait(8000)){throw 'No completion'}
       $t.Stop()
       $proc.Refresh()
       $cpu=$proc.TotalProcessorTime.TotalMilliseconds-$start
       $r=ConvertFrom-Json -InputObject ($reply.GetAwaiter().GetResult())
       if ($r.code -ne 0 -or $r.launch -or !$r.stdout -or [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($r.stdout)).Trim() -cne $image) {throw "Bad transport control response $r"}
       $sha=[Security.Cryptography.SHA256]::Create()
       try { $actual=[Convert]::ToHexString($sha.ComputeHash($receive,$head,$len)) } finally { $sha.Dispose() }
       if ($actual -cne $original){throw 'Payload bytes changed'}
       [pscustomobject]@{round=$trial;sender=$caller;bytes=$len;drain_ms=$drained;reply_ms=$t.Elapsed.TotalMilliseconds;cpu_ms=$cpu;sha256=$actual} |Export-Csv -NoTypeInformation -Append (Join-Path $dest 'samples.csv')
     }finally{$pipe.Dispose()}
   }
 }
 Write-Host "Verified Windows client transport on $Rounds matched rounds plus warm-ups, $len exact bytes per request"
} finally {
 foreach($caller in $clients.Keys){
  $proc=$clients[$caller]
  try{
   if(!$proc.HasExited){$proc.StandardInput.Close();if(!$proc.WaitForExit(6000)){$proc.Kill($true);$null=$proc.WaitForExit(5000)}}
   if($diagnostic.ContainsKey($caller) -and $diagnostic[$caller].IsCompleted){
      $diagnostic[$caller].GetAwaiter().GetResult()|Set-Content (Join-Path $dest "stderr-$caller.log")
   }
  }finally{$proc.Dispose()}
 }
 $actualHome=(Resolve-Path -LiteralPath $homePath).Path
 if ((Split-Path -Parent $actualHome) -cne $temp -or (Split-Path -Leaf $actualHome) -cne "wisp-test-upload-$token" -or (Get-Item -LiteralPath $actualHome).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) {throw 'Temporary home mismatch'}
 Remove-Item -LiteralPath $actualHome -Recurse -Force
}
