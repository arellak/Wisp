# Names and order are shared by the verifier, report and offline explorer.
from collections import OrderedDict
NAMES={
'stock':'Stock','shim':'Custom runtime','fast':'Fast / Docker CLI','resident':'Fast / resident',
}
STEPS={
 'workflow':"""inventory|Inventory, five sequential Docker commands
session-none|Container session, network off
session-bridge|Container session, default bridge""",
 'persistence':"""recover-list|List running services after recovery
recover-read|Read a flushed volume after reopening""",
 'idle':"""loaded-ps|List containers after builds
loaded-images|List images after builds""",
 'core':"""wisp-status|Wisp status, JSON
version|Start docker --version
ps|List containers
images|List images
networks|List networks
volumes|List volumes
image-inspect|Inspect Alpine image
create|Create, network off
start|Start, network off
exec-echo|Exec echo
inspect-runtime|Inspect selected runtime
stop|Stop, network off
rm|Remove stopped container
run-none|Run echo and remove, network off
run-bridge|Run echo and remove, bridge
true-none|Run true and remove, network off
true-bridge|Run true and remove, bridge
exec-true|Exec true""",
 'parallel':"""parallel-exec|Four execs into one container
parallel-run|Four runs, network off
parallel-bridge|Four runs, bridge""",
 'services':"""five-ps|List five services
five-stats|Memory of five services
pause|Pause
unpause|Unpause
restart|Restart
exec-work|Hash 192 MiB and write 1,024 files
body-hash|In guest, hash 192 MiB
body-files|In guest, write and hash 1,024 files""",
 'network':"""network-create|Create Docker bridge
network-connect|Connect running container
network-disconnect|Disconnect running container
network-container-create|Create on named bridge
network-rm|Remove Docker bridge
run-container-network|Run in existing container network
volume-create-local|Create labeled volume
volume-container-create|Create with volume, no copy
volume-create-anonymous|Create unnamed volume""",
 'compose':"""compose-up|Compose up, wait for three services
compose-exec|Compose exec, read shared file
compose-down|Compose down with volumes""",
 'ioextra':"""create-bridge|Create, bridge
start-bridge|Start, bridge
stop-bridge|Stop, bridge
rm-bridge|Remove, bridge
volume-fsync-24|Exec 24 separate fsync writes""",
 'http':"""docker-http|Run and fetch HTTP over bridge
four-docker-http|Four runs with HTTP
docker-echo|HTTP control, echo only
docker-true|HTTP control, true only""",
 'transfer':"""exec-4MiB-pipe|Exec, 4 MiB pipe round trip
run-4MiB-pipe|Run, 4 MiB pipe round trip
exec-4MiB-file|Exec, 4 MiB file round trip
run-4MiB-file|Run, 4 MiB file round trip
tty|Exec with TTY
stdout_16MiB|Read 16 MiB from stdout
stdin_16MiB|Send 16 MiB to stdin
stdout_200MB|Read 200 MB from stdout
volume_write|Write 32 MiB to volume and sync
volume_read|Read 32 MiB from volume
bind_write|Write 32 MiB to Windows bind and sync
bind_read|Read 32 MiB from Windows bind""",
 'builds':"""build-3|Uncached build, three RUN steps
build-3-offline|Same build, network off""",
 'layers':"""layers-miss|Fresh 64 MiB image layer
layers-hit|Rebuild unchanged image
layers-edit|Rebuild after editing final input""",
 'api':"""api-ps|List containers via API
api-create|Create via API
api-start|Start via API
api-inspect|Inspect via API
api-exec|Exec echo with exit check
api-exec-create|Exec phase, create
api-exec-attach|Exec phase, start and attach
api-exec-inspect|Exec phase, confirm exit
api-stop|Stop via API
api-remove|Remove via API""",
 'tasks':"""task-cold|Cold import and run
task-prepare|Prepare after pruning
task-prepared|Prepared echo
task-tag|Echo by tag
task-4|Four prepared echo jobs""",
 'cycle':"""prepare-after-restart|Verify saved Alpine and prepare
run-prepared|First prepared job after restart""",
 'peers':"""task-offline-echo|Echo offline
task-offline-true|True offline
four-local-http|Four jobs, private local peer each
four-bridge-http|Four jobs, private bridge each
docker-http|Docker control, HTTP
docker-echo|Docker control, echo
docker-true|Docker control, true""",
}
TITLES={
 'workflow':'Complete workflows',
 'persistence':'After clean restart','idle':'After post-build idle',
 'core':'Core commands','parallel':'Four simultaneous jobs','services':'Running services',
 'network':'Network and volumes','compose':'Compose','http':'Local HTTP service',
 'ioextra':'Bridge and synced writes','transfer':'Transfers and storage','builds':'Three-step builds','layers':'Layer reuse',
 'api':'Direct Docker API','tasks':'Offline tasks','peers':'Task networking','cycle':'Saved images'}
for k,raw in list(STEPS.items()):
 STEPS[k]=OrderedDict(line.split('|',1) for line in raw.splitlines())
for shape,desc in [('none','network off'),('bridge','bridge')]:
 prefix='api-run-'+shape
 STEPS['api'][prefix]='One-shot true, '+desc
 for stage in ['create','start','wait','remove']:
    STEPS['api'][prefix+'-'+stage]='One-shot '+stage+', '+desc
for n in (1,2,4,8):
 for shape,desc in [('same','same container'),('separate','separate containers')]:
    STEPS['api'][f'api-exec-{n}-{shape}']=f'{n}× exec, '+desc
for mode,name in [('local','Private peer'),('bridge','Private bridge')]:
 for suffix,desc in [('http','HTTP'),('tag-http','HTTP by tag'),('fresh-http','HTTP on demand'),('echo','echo'),('fresh-echo','echo on demand'),('true','true')]:
    STEPS['peers']['task-'+mode+'-'+suffix]=name+', '+desc
TAR={'build-3','build-3-offline','layers-miss','layers-hit','layers-edit'}
TITLES["repeat"] = "Longer check of CLI p95"
STEPS["repeat"] = {k: v for block in ("core", "services", "network") for k,v in STEPS[block].items()
                   if k in ("ps","images","volumes","image-inspect","rm","five-ps","unpause","network-create","volume-create-anonymous")}
def worklist(edition,block):
 rows=dict(STEPS[block])
 if edition=='resident':
    if block=='core':rows.pop('version')
    for key in list(rows):
        if key in TAR: rows[key+'-tar']=rows[key]+' (tar only)'
 return rows
