"""Launch a single isolated profile in a dedicated shell and retain its observed outputs."""
import argparse, csv, ctypes as ct, datetime, json, os, re, subprocess as sub, sys, time
from pathlib import Path
from ctypes import wintypes as W
if not __debug__ or os.name!='nt':raise SystemExit('Requires Windows with assertions enabled')
base=Path(__file__).resolve().parent
parser=argparse.ArgumentParser()
for arg in ['label','edition','blocks','edition-root','fast-root','results']:
    parser.add_argument('--'+arg,required=True)
for arg,default in [('rounds',5),('reopens',0),('seconds',30),('seed',1)]:parser.add_argument('--'+arg,type=int,default=default)
parser.add_argument('--firewall',choices=('nftables','iptables'),default='nftables')
a=parser.parse_args()
assert re.fullmatch('[a-z0-9-]+',a.label) and a.edition in ('stock','shim','fast','resident','archive','runc','wisp','crun','wisp-crun')
out=Path(a.results).resolve()/a.label
out.mkdir(parents=True,exist_ok=False)
K=ct.WinDLL('kernel32',use_last_error=True)
K.CreateToolhelp32Snapshot.restype=W.HANDLE
class Proc(ct.Structure):
    _fields_=[('size',W.DWORD),('usage',W.DWORD),('pid',W.DWORD),('heap',ct.c_size_t),('m',W.DWORD),('threads',W.DWORD),('parent',W.DWORD),('pri',W.LONG),('flags',W.DWORD),('name',W.WCHAR*260)]
def stamp():return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='milliseconds')
def snapshot():
    proc=Proc();proc.size=ct.sizeof(proc)
    h=W.HANDLE(K.CreateToolhelp32Snapshot(2,0)); found=[]
    try:
        ok=K.Process32FirstW(h,ct.byref(proc))
        assert ok
        while ok:
            name=proc.name.lower()
            if name in ('rustc.exe','cargo.exe','link.exe','cl.exe'):found.append(name)
            ok=K.Process32NextW(h,ct.byref(proc))
    finally: K.CloseHandle(h)
    mem=(ct.c_ulonglong*8)()
    mem[0]=ct.sizeof(mem)
    assert K.GlobalMemoryStatusEx(ct.byref(mem))
    t=(ct.c_ulonglong*3)()
    assert K.GetSystemTimes(*[ct.byref(t,8*i) for i in range(3)])
    return dict(utc=stamp(),available_mib=round(mem[2]/1048576,1),available_commit_mib=round(mem[4]/1048576,1),compiler_count=len(found),compilers=' '.join(sorted(found)),idle_ticks=t[0],machine_ticks=t[1]+t[2])
def error_tail():
    for src in [out/'stdout.txt',out/'stderr.txt',out/'host-errors.txt',*out.glob('wispd*.log')]:
        if src.exists():print(src.name,src.read_text(encoding='utf-8-sig',errors='replace')[-1100:],flush=True)
cmd=['pwsh','-NoLogo','-NoProfile','-File',str(base/'lab.ps1'),'-Edition',a.edition,'-EditionRoot',str(Path(a.edition_root).resolve()),'-FastRoot',str(Path(a.fast_root).resolve()),'-Result',str(out),'-Blocks',a.blocks,'-N',str(a.rounds),'-Reopens',str(a.reopens),'-Seed',str(a.seed),'-Seconds',str(a.seconds),'-Firewall',a.firewall]
print('Starting',a.label,a.edition,a.blocks,stamp(),flush=True)
with (out/'machine.csv').open('w',encoding='utf8',newline='') as f, (out/'stdout.txt').open('wb') as stdout, (out/'stderr.txt').open('wb') as stderr:
    m=snapshot()
    writer=csv.DictWriter(f,fieldnames=m.keys(),lineterminator='\n');writer.writeheader()
    assert m['available_mib']>6144 and m['available_commit_mib']>6144,m
    p=sub.Popen(cmd,stdout=stdout,stderr=stderr,stdin=sub.DEVNULL,creationflags=sub.CREATE_NO_WINDOW,cwd=Path(a.fast_root).resolve())
    next_message=0
    while True:
        writer.writerow(m);f.flush()
        if time.monotonic()>=next_message:
            log=(out/'stdout.txt').read_text(encoding='utf-8-sig',errors='replace')
            rows=[l for l in log.splitlines() if l.startswith(('BEGIN ','END ','Verified ','[warm','[reuse','[new','FAILED'))]
            print(a.label,rows[-1:] or 'preparing',int(m['available_mib']),'MiB available, compilers',m['compiler_count'],flush=True)
            next_message=time.monotonic()+35
        try:p.wait(timeout=1);break
        except sub.TimeoutExpired:m=snapshot()
    writer.writerow(snapshot())
if p.returncode!=0:
    error_tail()
    raise SystemExit(p.returncode)
raw=(out/'stdout.txt').read_text(encoding='utf-8-sig').replace('\r','').replace('\0','')
assert 'Removed only the temporary test home' in raw and 'Unregistered wisp-test-fast-' in raw
assert (out/'passed.txt').read_text(encoding='utf-8-sig').strip()=='Verified'
def load(p):
    with p.open(encoding='utf-8-sig',newline='') as f:return list(csv.DictReader(f))
# Commands such as wget may write the last byte without a line terminator.
frames=re.findall(r'(?ms)^@@start ([^\n]+)\n(.*?)@@end \1\n',raw)
pos=0;rows=0
for block in a.blocks.split(','):
    folder=out/block
    assert (folder/'passed.txt').read_text(encoding='utf-8-sig').strip()=='Verified'
    assert all(int(x['oom_kill'])==0 for x in load(folder/'resources.csv'))
    obs=load(folder/'samples.csv') if (folder/'samples.csv').exists() else []
    assert all(not x['error'] and float(x['ms'])>0 for x in obs)
    rows+=sum(int(x['round'])>0 for x in obs)
    counts={'network':9,'compose':3,'natural':2,'requests':2,'ports':2,'communication':2,'copyfile':2,'livecase':2,'ioarchive':1}
    if a.edition=='resident' and block in counts:
        cases=load(folder/'checks.csv')
        marked = [item for item in obs if item['work'] != 'upload-build-16m']
        assert len(cases)==len(marked)==(a.rounds+1)*counts[block]
        for check,item in zip(cases,marked,strict=True):
            key,body=frames[pos];pos+=1
            assert key==check['key']==item['round']+'/'+item['work'] and re.search(check['expected'],body.rstrip('\n')),(check,body)
            if block in ('natural','copyfile','ioarchive'):
                tags={item['key']:item['expected'] for item in load(folder/'tags.csv')}
                assert body.strip()==tags[key]
            if block=='communication' and item['work']=='network-members':
                ids=json.loads((folder/'objects.json').read_text(encoding='utf-8-sig'))
                obj,=json.loads(body)
                assert obj['Id']==ids['net'] and obj['Name']=='lab-members'
                member=obj['Containers'][ids['app']]
                assert member['Name']=='lab-member' and member['IPv4Address']
assert pos==len(frames)
host=load(out/'machine.csv')
summary=dict(verified=True,label=a.label,edition=a.edition,blocks=a.blocks,rounds=a.rounds,seed=a.seed,seconds=a.seconds,firewall=a.firewall,reopens=a.reopens,frames=pos,measurements=rows,compiler_samples=sum(int(x['compiler_count'])>0 for x in host),host_samples=len(host),min_free_mib=min(float(x['available_mib']) for x in host))
(out/'verified.json').write_text(json.dumps(summary,indent=2)+'\n',encoding='utf-8')
print('COMPLETE',json.dumps(summary),stamp(),flush=True)
