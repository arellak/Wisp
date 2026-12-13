import csv,math,statistics as st,sys,re,collections,hashlib,zipfile
from pathlib import Path
from statistics import median
from itertools import groupby
D=Path(__file__).resolve().parent
M=1048576
def read(n):
    p=D/(n+'.csv')
    if not p.exists():return []
    with p.open() as f:return list(csv.DictReader(f))
def write(n,rows):
    if not rows:return
    with (D/(n+'.csv')).open('w',newline='') as f:
        out=csv.DictWriter(f,fieldnames=rows[0].keys());out.writeheader()
        out.writerows(rows)
def values(x,k):return [float(z[k]) for z in x]
def md(x,k):return median(values(x,k))
def sub(x,**kw):return [z for z in x if all(str(z[k])==str(v) for k,v in kw.items())]
def stats(x):
    y=sorted(x)
    return [len(x),min(x),median(x),max(x),y[math.ceil(.95*len(x))-1] if len(x)>=20 else None,st.mean(x),median([abs(z-median(x)) for z in x])]
def grouped(rows,keys):
    dd=collections.defaultdict(list)
    for r in rows:dd[tuple(r[k] for k in keys)].append(r)
    return dd
def windows():
    data=[]
    for (case,i),rs in grouped(read('samples'),['case','cycle']).items():
        if len(rs)<2:continue
        def dif(k):return float(rs[-1][k])-float(rs[0][k])
        t=dif('uptime')
        rec=dict(case=case,cycle=i,n=len(rs),seconds=round(t,3),build_samples=sum(int(z['builds'])>0 for z in rs))
        for k in ('total','containers','engine','anon','file','shmem','daemon_mib','gui_mib'):
            unit=1 if k.endswith('mib') else M
            rec[k]=round(md(rs,k)/unit,4)
            rec[k+'_max']=round(max(values(rs,k))/unit,4)
        for k in ('usage_us','containers_us','engine_us','daemon_cpu_s','gui_cpu_s'):
            rec[k.split('_')[0]+'_pct_core']=round(100*dif(k)/(t*1e6 if k.endswith('_us') else dif('elapsed')),5)
        data.append(rec)
    write('windows',data)
    return data
def phases():
    data=[]
    for f in D.glob('*-wispd.*log.log'):
        log=f.read_text(errors='replace')
        times=re.findall(r'engine started in (\d+) ms \(launched (\d+), agent connected (\d+), containerd spawned (\d+), containerd ready (\d+), dockerd ready (\d+), agent ready (\d+), transport ready (\d+)',log)
        if len(times) not in (21,22,12):continue
        drive={21:'G',22:'C',12:'G-repeat'}[len(times)]
        for j,nums in enumerate(times):
            ready,start,agent,spawn,cont,dock,a,t=map(int,nums)
            if drive=='G':mode,cycle=('full',j) if j<=10 else ('lazy',j-10)
            else:mode,cycle=('lazy' if j%2 else 'full',j//2)
            data.append(dict(drive=drive,mode=mode,cycle=cycle,supervisor_to_launch=start,launch_to_agent=agent-start,agent_to_containerd_ready=cont-agent,containerd_to_docker_ready=dock-cont,docker_to_transport=t-dock,total_ms=ready))
    write('phases',data)
def timings():
    summary=[]
    for file,keys in [('daemon',[]),('gui',['case']),('full',[]),('lazy',[]),('paired',[]),('paired-g',[]),('desktop-queries',[]),('pulls',['image','state']),('queries',['case','command']),('operations',[]),('builds',['size_mib','workload','mode'])]:
        items=[r for r in read(file) if r.get('cycle')!='0' and r.get('case')!='preflight']
        for info,rr in grouped(items,keys).items():
            for k in rr[0]:
                if (k.endswith('_ms') or k=='ms') and rr[0][k]:
                    v=stats(values(rr,k))
                    summary.append(dict(source=file,scenario=' '.join(info),metric=k,**dict(zip(['n','min','median','max','p95','mean','mad'],[round(z,4) if z!=None else '' for z in v]))))
    write('timings',summary)
    return summary
if __name__=='__main__':
    phases()
    for z in windows():print(z['case'],z['cycle'],z['n'],*[round(z[k],2) for k in ('daemon_mib','gui_mib','engine','containers','total','usage_pct_core','containers_pct_core')])
    for z in timings():
        if z['source']!='queries':print(z['source'],z['scenario'],z['metric'],z['n'],z['median'],z['min'],z['max'])
