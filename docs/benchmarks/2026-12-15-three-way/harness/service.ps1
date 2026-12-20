$portBase=18181
$serve=@'
set -eu
serve_one(){
    port=$1
    fifo=/tmp/request.$port
    test -p "$fifo" || mkfifo "$fifo"
    while true; do
        {
          { IFS= read -r line; while IFS= read -r key; do test "$key" != "$(printf '\r')" || break; done; } < "$fifo"
          case "$line" in
             'GET /ok HTTP/'*) token="reply-$port" ;;
             'GET /slow HTTP/'*) sleep 16; token=late ;;
             *) token=bad ;;
          esac
          printf 'HTTP/1.1 200 OK\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#token}" "$token"
        } | nc -n -l -p "$port" > "$fifo" || true
    done
}
for p in 18181 18182 18183 18184; do serve_one "$p" & done
wait
'@
$serve=$serve.Replace("`r","")
function Start-TestService {
 $av=@('forward','run','--name','peer-server','--init','-d','--pull=never')
 foreach($p in $portBase..($portBase+3)) {$av+=@('-p',("127.0.0.1:{0}:{0}" -f $p))}
 $null=Invoke-Check ($av+@('alpine:latest','sh','-ec',$serve))
 $script:serverId=Invoke-Check @('inspect','--format','{{.Id}}','peer-server')
 if($serverId -cnotmatch '^[a-f0-9]{64}$'){throw "Missing server: $serverId"}
 Confirm-TestService
}
function Confirm-TestService {
 foreach($p in $portBase..($portBase+3)) {
  $ans=Invoke-Check @('exec','peer-server','wget','-qO-',"http://127.0.0.1:$p/ok")
  if($ans -cne "reply-$p"){throw "Wrong service response $ans"}
 }
}
function Get-TestRequest([string]$kind, [int]$port, [string[]]$command, [bool]$byTag=$false) {
 $av=@('task','run')
 if (!$byTag) {$av+='--prepared'}
 if ($kind -eq 'offline') {}
 elseif ($kind -in @('local','bridge','local-fresh','bridge-fresh')) {
    $av+=@('--peer',"$port")
    if ($kind.StartsWith('bridge')) {$av+='--bridge'}
    if ($kind.EndsWith('-fresh')) {$av+='--fresh-network'}
 } else {throw "Unknown variant $kind"}
 $av+=if ($byTag){'alpine:latest'}else{$digest}
 $av+='--'
 $av+=$command
 $av
}
function Read-TestState([string]$label, [int]$expected=-1) {
 $check=@'
set -eu
pid=$(pidof wisp-agent)
test -d /proc/$pid
test "$(readlink /proc/self/ns/net)" != "$(readlink /proc/$pid/ns/net)"
test "$(readlink /proc/$(pidof dockerd)/ns/net)" = "$(readlink /proc/$pid/ns/net)"
! grep -Eq 'wisp-(port|br)' "/proc/$pid/net/dev" || exit 1
test -z "$(ls -A /var/lib/wisp-fast-v1/oci | grep -Ev '^\.(cache|empty-directory)$' || true)"
test -z "$(find /sys/fs/cgroup/wisp -name 'wf-*')"
test -z "$(find /var/lib/wisp-fast-v1/jobs -name config.json)"
test "$(ls -1 /var/lib/wisp-fast-v1/jobs | wc -l)" -le 4
for f in /proc/$pid/fd/*; do readlink "$f" || true; done | grep -c '^net:\[' || true
ls /proc/$pid/fd | wc -l
awk '/^VmRSS:/ {print $2}' /proc/$pid/status
cat /proc/$pid/net/dev | awk -F: 'NF==2 {gsub(" ","",$1);print $1}' | sort | tr '\n' ' '
echo
'@
 $values=@(Invoke-LabGuest @('sh','-ec',$check.Replace("`r","")))
 if($values.Count -lt 4){throw "Incomplete guest status $values"}
 if($expected -ge 0 -and [int]$values[0] -ne $expected){throw "Guest has $($values[0]) network descriptors, expected $expected"}
 [pscustomobject]@{stage=$label;namespace_handles=[int]$values[0];agent_fds=[int]$values[1];agent_rss_kib=[int]$values[2];links=$values[3].Trim()} | Export-Csv -NoTypeInformation -Append (Join-Path $out 'states.csv')
 Write-Host "$label netns=$($values[0]) fds=$($values[1]) rss=$($values[2]) KiB"
}
function Get-TestDigest {
 $id=Invoke-Check @('task','prepare','--slots','4','alpine:latest')
 if($id -cnotmatch '^sha256:[a-f0-9]{64}$'){throw 'Bad preparation'}
 $id
}
$web=@('/bin/sh','-ec','exec wget -qO- "http://$WISP_PEER/ok"')
$simple=@('/bin/echo','OK')
$allKinds=@('local','local-fresh','bridge','bridge-fresh')
Confirm-Empty
