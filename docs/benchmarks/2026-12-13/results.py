from summarize import *
from figures import pulls,boots,recovery
phases()
windows()
timings()
def only(n):
    return [r for r in read(n) if r.get('cycle')!='0' and r.get('case')!='preflight']
def neat(v,p=1):return f'{v:.{p}f}'
def bounds(data,k,scale=1,p=0):
    v=values(data,k)
    return f'{neat(min(v)/scale,p)}–{neat(max(v)/scale,p)}'
def span(data,k,scale=1,p=0):
    return f'{neat(md(data,k)/scale,p)} ({bounds(data,k,scale,p)})'
def table(head,rows):
    fmt=lambda row:'| '+' | '.join(map(str,row))+' |'
    return '\n'.join([fmt(head),fmt(['---']+['---:']*(len(head)-1))]+[fmt(r) for r in rows])
daemon=only('daemon');gui=only('gui');pr=only('paired')
g=only('full');lazy=only('lazy');ph=only('phases');gr=only('paired-g')
ops=only('operations');q=read('queries')
win=read('windows');samples=read('samples')
pull=read('pulls');build=only('builds')
def pulltable():
    a=[]
    for name in ['alpine:3.22','redis:7-alpine','nginx:alpine']:
        x=sub(pull,image=name)
        a.append([f'`{name}`',x[0]['layers'],neat(float(x[0]['size'])/M),*[span(sub(x,state=s),'ms',1000,2) for s in ['empty','present']]])
    return table(['Image','Layers','Local MiB','Empty store, s','Present, s'],a)
def guitable():
    a=[]
    for name in ['stopped','running']:
        x=sub(gui,case=name)
        a.append([name.capitalize(),len(x),*[span(x,k) for k in ('visible_ms','responsive_ms','close_ms')],neat(md(x,'gui_mib'),2)])
    return table(['Engine','Cycles','Visible, ms','Responding, ms','Close, ms','GUI MiB'],a)
def runner():
    a=[]
    for label,rs,k in [('Start wispd to IPC state reply',daemon,'ipc_ms'),('Run wisp status --json',daemon,'status_ms'),('Run wisp shutdown to CLI exit',daemon,'shutdown_command_ms'),('Run wisp shutdown to daemon exit',daemon,'shutdown_exit_ms')]:
        count,lo,mid,hi,p95,*_=stats(values(rs,k))
        a.append([label,count,neat(mid),neat(p95),neat(lo),neat(hi)])
    return table(['No engine running','n','Median ms','p95 ms','Min ms','Max ms'],a)
def engine():
    rows=[]
    for desc,rr,fs in [('C · new daemon',pr,['launch_ps_ms','stop_ms']),('C · resident daemon',pr,['lazy_ms','shutdown_exit_ms']),('G repeat · new daemon',gr,['launch_ps_ms','stop_ms']),('G repeat · resident daemon',gr,['lazy_ms','shutdown_exit_ms']),('G initial · new daemon',g,['launch_ps_ms','shutdown_exit_ms']),('G initial · resident daemon',lazy[1:],['ps_ms','stop_ms'])]:
        if rr:rows.append([desc,len(rr),span(rr,fs[0],1000,3),'Engine' if fs[1]=='stop_ms' else 'Daemon',span(rr,fs[1])])
    return table(['Wisp path','n','Start to ps, s','Stop scope','Stop, ms'],rows)
def phases_table():
    rows=[]
    for drive in ['C','G-repeat','G']:
        for name in ['full','lazy']:
            r=sub(ph,drive=drive,mode=name)
            if drive=='G' and name=='lazy':r=r[1:]
            if not r: continue
            rows.append([drive+' · '+('new' if name=='full' else 'resident'),*[neat(md(r,k),0) for k in list(r[0])[3:]]])
    return table(['Daemon','Pre-launch','To agent','To containerd','To dockerd','To transport','Internal total'],rows)
def workloads():
    a=[];b=[];c=[];e=[]
    for name,lab in [('zero','No containers'),('sleep','1 sleeper'),('five','5 sleepers'),('cpu','Half-core CPU'),('memory','64 MiB in /dev/shm')]:
        z=sub(win,case=name)
        if not z:continue
        a.append([lab,len(z),*[neat(md(z,k),2) for k in ('daemon_mib','engine','containers','total')],bounds(z,'total',1,1)])
        b.append([lab,*[neat(md(z,k),2) for k in ('daemon_pct_core','engine_pct_core','containers_pct_core','usage_pct_core')]])
        x=[sub(q,case=name,command=kind) for kind in ['ps','status']]
        if all(x):
            c.append([lab,len(x[0]),*[neat(v,1) if v!=None else '—' for r in x for v in (md(r,'ms'),stats(values(r,'ms'))[4])]])
        zz=sub(win,case='gui-'+name)
        if zz:e.append([lab,len(zz),*[neat(md(zz,k),2) for k in ('gui_mib','daemon_mib','gui_pct_core','daemon_pct_core','total')],neat(md(sub(q,case='gui-'+name,command='ps'),'ms'),1)])
    return (table(['Workload','Runs','wispd','Engine','Containers','Whole group','Group range'],a),
            table(['Workload','wispd','Engine','Containers','Whole group'],b),
            table(['Workload','n each','ps median','ps p95','status median','status p95'],c),
            table(['Workload','Runs','GUI MiB','wispd MiB','GUI CPU','wispd CPU','Group MiB','ps ms'],e))
def operationtable():
    if not ops:return ''
    return table(['Command','n','Median ms','Range ms'],[[n,len(ops),neat(md(ops,k)),bounds(ops,k,1,1)] for n,k in zip(['create','start','exec echo OK','stop','rm','run --rm echo OK'],['create_ms','start_ms','exec_ms','stop_ms','remove_ms','oneshot_ms'])])
def buildtable():
    x=[]
    for bg in ['none','sleep','cpu']:
        z=sub(build,workload=bg,size_mib=64)
        if len(z)==9:x.append([bg,*[span(sub(z,mode=m),'ms',1000,2) for m in ['miss','hit','edit']]])
    return table(['Background container','Rebuild, s','Full cache hit, s','Changed file, s'],x)
if __name__=='__main__':
    for t in (runner(),guitable(),engine(),phases_table(),pulltable(),*workloads(),operationtable(),buildtable()):print(t,'\n')
