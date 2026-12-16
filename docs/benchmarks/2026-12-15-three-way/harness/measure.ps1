# Command timings exclude allocation of the ProcessStartInfo and post-command assertions.
function Save-Usage([string]$stage) {
 $stats=Invoke-LabGuest @('sh','-ec','cd /sys/fs/cgroup/wisp; cat memory.current memory.peak; head -1 cpu.stat; grep "^oom_kill " memory.events')
 $daemon=$script:daemon
 $daemon.Refresh()
 $c=$script:client
 if ($c){$c.Refresh()}
 $windows=[Diagnostics.Process]::GetCurrentProcess()
 $oom=$stats[3].Split(' ')[1]
 if([long]$oom -ne 0){throw 'OOM kill in Wisp fixture'}
 [pscustomobject]@{stage=$stage;utc=[datetime]::UtcNow.ToString('o');guest_bytes=$stats[0];peak_guest_bytes=$stats[1];guest_cpu_us=$stats[2].Split(' ')[1];oom_kill=$oom;daemon_ms=$daemon.TotalProcessorTime.TotalMilliseconds;daemon_peak_ws=$daemon.PeakWorkingSet64;daemon_ws=$daemon.WorkingSet64;client_ms=if ($c){$c.TotalProcessorTime.TotalMilliseconds}else{0};client_peak_ws=if ($c){$c.PeakWorkingSet64}else{0};client_ws=if ($c){$c.WorkingSet64}else{0};ps_ms=$windows.TotalProcessorTime.TotalMilliseconds;builds=@(Get-Process rustc,cargo,link,cl -ErrorAction SilentlyContinue).Count} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'resources.csv')
}
function Write-Time([string]$work,[double]$elapsed,[double]$units=0,[string]$fail='') {
 [pscustomobject]@{series=$pathType;work=$work;round=$round;ms=$elapsed;units_s=if($units){$units*1000/$elapsed}else{''};error=$fail;utc=[datetime]::UtcNow.ToString('o')} | Export-Csv -NoTypeInformation -Append $csv
}
function Show-Latest([string]$stage) {}
function Get-DockerProcess([string[]]$av) {
 if($guestName -cnotmatch '^wisp-test-fast-[a-f0-9]{32}$' -or $endpoint -cne "npipe:////./pipe/$guestName-docker" -or $dockerConfig -cne (Join-Path $profilePath 'docker')) {throw 'Expected isolated endpoint'}
 $si=[Diagnostics.ProcessStartInfo]::new()
 $si.FileName=$dockerExe
 $si.UseShellExecute=$false
 $si.CreateNoWindow=$true
 $si.RedirectStandardOutput=$true
 $si.RedirectStandardError=$true
 $si.Environment['DOCKER_HOST']=$endpoint
 $si.Environment['DOCKER_CONFIG']=$dockerConfig
 foreach ($a in $av) {$si.ArgumentList.Add($a)}
 $si
}
function Invoke-DockerProcess($si) {
 $p=[Diagnostics.Process]::Start($si)
 try {
   $so=$p.StandardOutput.ReadToEndAsync()
   $se=$p.StandardError.ReadToEndAsync()
   if (!$p.WaitForExit(90000)) {$p.Kill($true);throw 'CLI timeout'}
   $result=$so.GetAwaiter().GetResult().TrimEnd([char[]]"`r`n")
   $err=$se.GetAwaiter().GetResult()
   if ($p.ExitCode -ne 0) {throw "Docker $($p.ExitCode) $err"}
   if ($result) {$result -split '\r?\n'}
 } finally {$p.Dispose()}
}
function Read-DockerJson([string[]]$av) {
 $reply=Invoke-DockerProcess (Get-DockerProcess $av)
 if (!$reply){throw 'Missing Docker reply'}
 ($reply -join "`n") | ConvertFrom-Json
}
function Invoke-Check([string[]]$av) {
 # Keep setup and verification on the same CLI for all versions. Fast tasks have no CLI equivalent.
 if ($av[0] -eq 'task') {
   if(!$resident){throw 'Task commands require the resident client'}
   $r=Invoke-WispFast @av
   if($LASTEXITCODE -ne 0){throw "Task verification failed $av"}
   return $r
 }
 if ($av[0] -eq 'forward') {$av=$av[1..($av.Length-1)]}
 Invoke-DockerProcess (Get-DockerProcess $av)
}
function Measure-Call([string]$work,[string[]]$av,[string]$expect='',[double]$units=0) {
 $isCli=$pathType -eq 'docker'
 if ($isCli) {$si=Get-DockerProcess $av}
 $t=[Diagnostics.Stopwatch]::StartNew()
 try {
   if ($isCli) {$r=Invoke-DockerProcess $si}
   else {$r=Invoke-WispFast @av}
   $t.Stop()
   if (!$isCli -and $global:LASTEXITCODE -ne 0) {throw "exit $global:LASTEXITCODE"}
   if ($expect -and ($r -join "`n") -cnotmatch $expect) {throw "Wrong result for $work [$r]"}
   Write-Time $work $t.Elapsed.TotalMilliseconds $units
   $r
 } catch {Write-Time $work $t.Elapsed.TotalMilliseconds 0 $_.Exception.Message; throw}
}
function Measure-Group([string]$work,[object[]]$jobs,[string[]]$expect,[double]$units=0) {
 if ($pathType -ne 'docker'){
    Measure-FastGroup $work $jobs $expect $units
    return
 }
 $starts=@(foreach($av in $jobs){Get-DockerProcess $av})
 $running=[Collections.Generic.List[object]]::new()
 $answers=[string[]]::new($jobs.Count)
 $timer=[Diagnostics.Stopwatch]::StartNew()
 try {
   foreach ($si in $starts) {
     $p=[Diagnostics.Process]::Start($si)
     $running.Add(@{P=$p;Out=$p.StandardOutput.ReadToEndAsync();Err=$p.StandardError.ReadToEndAsync()})
   }
   for ($iJob=0;$iJob -lt $jobs.Count;$iJob++) {
     $job=$running[$iJob]
     if (!$job.P.WaitForExit(60000)) {throw 'Parallel Docker timed out'}
     $answers[$iJob]=$job.Out.GetAwaiter().GetResult().TrimEnd()
     $err=$job.Err.GetAwaiter().GetResult()
     if ($job.P.ExitCode -ne 0) {throw "Parallel $iJob failed $err"}
   }
   $timer.Stop()
   if (($answers -join '|') -cne ($expect -join '|')) {throw "Invalid output $answers"}
   Write-Time $work $timer.Elapsed.TotalMilliseconds $units
 } finally {foreach ($job in $running) {if (!$job.P.HasExited) {$job.P.Kill($true)};$job.P.Dispose()}}
}
function Measure-FastGroup([string]$work,[object[]]$jobs,[string[]]$expect,[double]$units=0) {
 $t=[Diagnostics.Stopwatch]::StartNew()
 try {
   $results=@(Invoke-WispFastParallel -Commands $jobs)
   $t.Stop()
   if ($global:LASTEXITCODE -ne 0 -or $results.Count -ne $jobs.Count) {throw "parallel exit $global:LASTEXITCODE, $($results.Count) results"}
   for ($k=0;$k -lt $results.Count;$k++) {
     $part=$results[$k]
     if ($part.ExitCode -ne 0 -or [Text.Encoding]::UTF8.GetString($part.Stdout).TrimEnd() -cne $expect[$k]) { throw "parallel $work job $k failed $([Text.Encoding]::UTF8.GetString($part.Stderr))" }
   }
   Write-Time $work $t.Elapsed.TotalMilliseconds $units
 } catch {Write-Time $work $t.Elapsed.TotalMilliseconds 0 $_.Exception.Message; throw}
}
function Confirm-Empty {
 $left=Invoke-Check @('ps','-a','-q')
 if ($left) {throw "Unexpected leftover container $left"}
}

function Measure-Shell([string]$work,[string[]]$av,[string]$expect='^$') {
 if($pathType -eq 'docker') {
   $null=Measure-Call $work $av $expect
   return
 }
 $watch=[Diagnostics.Stopwatch]::new()
 $key="$round/$work"
 [Console]::WriteLine("@@start $key")
 try {
   $watch.Start()
   $response=Invoke-WispFast @av
   $watch.Stop()
   if ($global:LASTEXITCODE -ne 0) {throw "exit $global:LASTEXITCODE for $key $av"}
   if ($null -ne $response) {
     foreach ($line in $response) {[Console]::WriteLine($line)}
   }
   [Console]::WriteLine("@@end $key")
   [pscustomobject]@{key=$key;expected=$expect;returned_in_shell=($null -ne $response)} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'checks.csv')
   Write-Time $work $watch.Elapsed.TotalMilliseconds
 } catch {Write-Time $work $watch.Elapsed.TotalMilliseconds 0 $_.Exception.Message;throw}
}
