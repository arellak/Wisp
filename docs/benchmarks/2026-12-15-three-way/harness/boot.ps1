# Observe an empty engine on a disk with the local Alpine image already imported.
if ($resident) {throw 'Use the identical docker.exe launch path for this block'}
$sleeping=@()
function Wait-ProfileStopped {
 $limit=[datetime]::UtcNow.AddSeconds(35)
 while (@(Read-LabDistros -Running) -contains $guestName) {
   if([datetime]::UtcNow -gt $limit){throw 'Timed out waiting for the owned guest to stop'}
   Start-Sleep -Milliseconds 180
 }
}
$inspectArgs=New-HostCall $wispExe @('status','--json')
$stopArgs=New-HostCall $wispExe @('stop')
$psArgs=Get-DockerProcess @('ps')
for($round=0;$round -le $N;$round++) {
 $timer=[Diagnostics.Stopwatch]::StartNew()
 $null=Invoke-DockerProcess $stopArgs
 $timer.Stop()
 Write-Time 'engine-stop' $timer.Elapsed.TotalMilliseconds
 Wait-ProfileStopped
 $result=Invoke-DockerProcess $inspectArgs
 if ((($result -join ' ')|ConvertFrom-Json).engine.status -cne 'stopped') {throw 'Did not stop the engine'}
 Start-Sleep -Milliseconds 300
 $memory= & python -B "$PSScriptRoot\stopped.py" $script:daemon.Id
 if ($LASTEXITCODE -or [double]$memory -le 0){throw 'Daemon counters missing'}
 [pscustomobject]@{round=$round;private_mib=$memory;utc=[datetime]::UtcNow.ToString('o')} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'stopped.csv')
 $vm=[bool](Get-Process vmmemWSL -ErrorAction SilentlyContinue)
 $timer.Restart()
 $msg=Invoke-DockerProcess $psArgs
 $timer.Stop()
 if (($msg -join ' ') -notmatch 'CONTAINER ID') {throw 'Missing list response'}
 $metric=if ($vm){'lazy-warm'}else{'lazy-cold'}
 Write-Time $metric $timer.Elapsed.TotalMilliseconds
 Confirm-Empty
}
# Classify a cold start only if WSL has actually exited unaided. Leave other people's sessions alone.
Stop-LabEngine
$otherVM=[bool](Get-Process vmmemWSL -ErrorAction SilentlyContinue)
$pending=(@((& wsl.exe --list --running --quiet) -replace "`0",'' | Where-Object { $_ -match '\S' })).Count
if ($LASTEXITCODE){throw 'Could not check for existing WSL sessions'}
if ($otherVM -and !$pending) {
 $limit=[datetime]::UtcNow.AddSeconds(18)
 while ((Get-Process vmmemWSL -ErrorAction SilentlyContinue) -and [datetime]::UtcNow -lt $limit) {Start-Sleep -Milliseconds 400}
}
Start-LabEngine 'opportunistic'
Assert-Profile
