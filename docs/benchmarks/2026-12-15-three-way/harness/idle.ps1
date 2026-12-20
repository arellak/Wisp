# Record post-build memory without polling the Docker API during the idle window.
$readout=@'
set -eu
cd /sys/fs/cgroup/wisp
i=0
while : ; do
  read -r up rest < /proc/uptime
  read -r total < memory.current
  read -r peak < memory.peak
  cpu=$(awk '/^usage_usec /{print $2}' cpu.stat)
  pages=$(awk '/^anon /{a=$2} /^file /{b=$2} /^shmem /{c=$2} /^kernel /{d=$2} END{print a,b,c,d}' memory.stat)
  oom=$(awk '/^oom_kill /{print $2}' memory.events)
  printf '%s %s %s %s %s %s %s\n' "$i" "$up" "$total" "$peak" "$cpu" "$pages" "$oom"
  test "$i" -lt "$1" || break
  i=$((i+1))
  sleep 1
done
'@
$begin=[datetime]::UtcNow
$lines=@(Invoke-LabGuest @('sh','-ec',$readout.Replace("`r",''),'idle',"$Seconds"))
$duration=([datetime]::UtcNow-$begin).TotalSeconds
if($lines.Count -ne ($Seconds+1) -or $duration -lt $Seconds*.95){throw 'Missing samples in the post-build window'}
$first=0
$observations=for($k=0;$k -le $Seconds;$k++){
 $parts=$lines[$k].Split(' ')
 if($parts.Count -ne 10 -or [int]$parts[0] -ne $k -or [int]$parts[9] -ne 0){throw "Incomplete cgroup counters at $k"}
 if($k -eq 0){$first=[double]$parts[1]}
 [pscustomobject]@{
  delay_s=$k;actual_s=([double]$parts[1]-$first);utc=$begin.ToString('o')
  total_mib=([double]$parts[2]/1MB);peak_mib=([double]$parts[3]/1MB);cpu_us=[long]$parts[4]
  anon_mib=([double]$parts[5]/1MB);file_mib=([double]$parts[6]/1MB);shmem_mib=([double]$parts[7]/1MB);kernel_mib=([double]$parts[8]/1MB);oom_kill=0
 }
}
$observations | Export-Csv -NoTypeInformation (Join-Path $out 'reclaim.csv')
Write-Host "Idle after the layer builds. $($observations[0].total_mib) MiB to $($observations[-1].total_mib) MiB after $duration seconds."
for($round=0;$round -le $N;$round++){
 $null=Measure-Call 'loaded-ps' @('ps') 'CONTAINER ID'
 $null=Measure-Call 'loaded-images' @('image','ls') 'alpine'
}
