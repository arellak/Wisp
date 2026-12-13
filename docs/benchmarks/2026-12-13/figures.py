from summarize import *
from html import escape
navy='#183041';muted='#496275';grid='#d9e3eb';green='#057866';blue='#2461ac';rust='#ae4819'
class Svg:
    def __init__(self,title,h,note):
        self.body=[f'<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="{h}" viewBox="0 0 1000 {h}" font-family="Segoe UI,Arial,sans-serif"><title>{escape(title)}</title><rect width="1000" height="{h}" fill="#f8fafc" rx="14"/>']
        self.text(32,42,title,25,navy,'start',700)
        self.text(32,72,note,17,muted)
    def text(self,x,y,txt,size=16,c=navy,align='start',weight=400):
        self.body.append(f'<text x="{x}" y="{y}" text-anchor="{align}" font-size="{size}" font-weight="{weight}" fill="{c}">{escape(str(txt))}</text>')
    def line(self,x,y,a,b,c=grid,w=1):
        self.body.append(f'<line x1="{x}" y1="{y}" x2="{a}" y2="{b}" stroke="{c}" stroke-width="{w}"/>')
    def save(self,name):
        (D/(name+'.svg')).write_text('\n'.join(self.body+['</svg>']),encoding='utf-8')
    def dot(self,x,y,r,c):
        self.body.append(f'<circle cx="{x}" cy="{y}" r="{r}" fill="{c}" stroke="white" stroke-width="1.5"/>')
def pulls():
    a=read('pulls')
    s=Svg('A local copy still takes about 1.2 seconds to check',396,'Docker Hub  /  Seconds to successful pull  /  Median of five, with the full observed range')
    for n in range(0,11,2):
        x=235+n*64
        s.line(x,108,x,350)
        s.text(x,377,n,16,muted,'middle')
    for i,img in enumerate(['alpine:3.22','redis:7-alpine','nginx:alpine']):
        for j,state in enumerate(['empty','present']):
            y=129+87*i+32*j
            z=[k/1000 for k in values(sub(a,image=img,state=state),'ms')]
            c=blue if j==0 else green
            s.text(32,y+6,img if not j else 'Already local',17,c,'start',650 if not j else 450)
            s.line(235,y,235+64*median(z),y,c,13)
            s.line(235+64*min(z),y,235+64*max(z),y,navy,2)
            for k in (min(z),max(z)):s.line(235+64*k,y-5,235+64*k,y+5,navy,2)
            s.text(960,y+6,f'{median(z):.2f} s',17,c,'end',650)
    s.save('pull-times')
def boots():
    rows=read('paired')[1:]
    full=read('full')[1:]
    s=Svg('Time to the first successful docker ps with WSL already running',430,'Seconds from launch  /  Each dot is one test  /  Vertical marks show Wisp medians')
    scale=26
    for n in range(0,26,5):
        x=240+n*scale
        s.line(x,106,x,354)
        s.text(x,383,str(n)+' s',16,muted,'middle')
    for i,(label,rs,k,c) in enumerate([('Wisp · C · resident',rows,'lazy_ms',green),('Wisp · C · new daemon',rows,'launch_ps_ms',blue),('Wisp · G · new, repeat',read('paired-g')[1:],'launch_ps_ms',blue),('Wisp · G · new, initial',full,'launch_ps_ms',blue),('Docker Desktop',read('desktop-first')+read('desktop'),'launch_ps_ms',rust)]):
        y=124+i*54
        z=sorted([t/1000 for t in values(rs,k)])
        s.text(30,y+6,label,16,navy,'start',600)
        s.line(240+min(z)*scale,y,240+max(z)*scale,y,c,2)
        for j,v in enumerate(z):s.dot(240+v*scale,y+((j*3)%5-2)*8 if i!=4 else y,4.7,c)
        if i!=4:
            x=240+median(z)*scale
            s.line(x,y-22,x,y+22,navy,2.4)
            s.text(966,y+6,f'{median(z):.2f} s',17,c,'end',700)
        else:
            for v in z:s.text(240+v*scale,y-15,f'{v:.2f} s',15,c,'middle',600)
    s.text(30,411,'Desktop reported active containers on launch 2. Wisp used empty test engines. Test conditions differed.',15,muted)
    s.save('starts')
def recovery():
    a=sub(read('samples'),case='large');b=sub(read('samples'),case='recovery')
    if not b:return
    s=Svg('Memory during a 1 GiB image build and 85 seconds of idle time',424,'Wisp cgroup, MiB  /  One sample per second  /  The vertical line marks the start of the idle window')
    t0=float(a[0]['uptime'])
    end=float(b[-1]['uptime'])-t0
    peak=max(values(a+b,'total'))/M
    cap=math.ceil(peak/400)*400
    def x(v):return 90+850*v/end
    def y(v):return 352-232*v/cap
    for i in range(5):
        v=int(cap*i/4)
        s.line(90,y(v),940,y(v))
        s.text(76,y(v)+6,v,16,muted,'end')
    for i in range(0,int(end)+1,30):s.text(x(i),380,str(i)+' s',16,muted,'middle')
    cut=x(float(b[0]['uptime'])-t0)
    s.line(cut,110,cut,352,rust,2)
    s.text(cut-10,104,'Build',16,rust,'end',600)
    s.text(cut+10,104,'Idle',16,rust,'start',600)
    for k,c in [('total',blue),('file',green)]:
        pts=' '.join(f"{x(float(r['uptime'])-t0):.2f},{y(float(r[k])/M):.2f}" for r in a+b)
        s.body.append(f'<polyline points="{pts}" stroke="{c}" fill="none" stroke-width="3.2"/>')
    s.text(90,410,'Total memory',16,blue,'start',650)
    s.text(280,410,'File cache, included in total',16,green,'start',650)
    s.save('recovery')
if __name__=='__main__':
    pulls()
    if read('paired'):boots()
    recovery()
