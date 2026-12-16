'use strict'
const $ = id => document.getElementById(id)
const data = JSON.parse($('data').textContent)
const lanes = ['stock','shim','fast','resident'], shared = lanes.slice(0,3)
const names = {...data.names,stock:'Stock',shim:'Custom',fast:'Fast · Docker CLI',resident:'Fast · resident'}
const short = {...names,fast:'Fast CLI',resident:'Resident'}
const tracks = ['#d3d8d0','#efbc7d','#85d1f6','#b8ee9a']
const fills = ['#6b7b7f','#af691b','#217c9d','#007459']
const tabs = ['commands','api','system','tasks','controls','method']
const defaults = {commands:'qualify',api:'all',tasks:'all',controls:'workflow'}
const state = {stat:'median_ms',tab:'commands',ref:'stock',set:'qualify',order:'group',opened:new Set()}
const modifiers = {commands:'Current workloads',api:'Direct Docker API',tasks:'Fast tasks',controls:'Additional controls',
  system:'Startup, memory and CPU',method:'How the comparison works'}
const extra = {
 'five-stats':'Fast reads one memory snapshot. Docker samples over time to compute CPU usage.',
 'build-3':'Archive creation is included in the resident path.',
 'build-3-offline':'Only this build disables networking. Packing is timed.',
 'layers-edit':'Only the final small input changes.',
 'layers-hit':'Unchanged 64 MiB image context.',
 'layers-miss':'A new random 64 MiB input forces fresh work.',
 'wisp-status':'A new wisp.exe process runs on all paths.',
 'version':'Fresh docker.exe process. No resident equivalent.',
 'compose-up':'All paths use the Compose plugin.',
 'compose-down':'All paths use the Compose plugin.',
 'compose-exec':'All paths use the Compose plugin.',
 'volume-fsync-24':'An existing container writes 24 files and syncs each.',
 'body-files':'Part of the larger in-container job.',
 'body-hash':'Part of the larger in-container job.',
 'prepare-after-restart':'Starts after the engine has reopened. The saved files must pass verification.',
 'task-cold':'Task cache pruned, Docker image already local.',
 'run-prepared':'First job after preparing the saved image.'
}
let visible=[],columns=[],exportRows=[],currentRows=[]
const esc = value => String(value).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'})[c])
const number = (v,places=1) => v==null||v===''?'—':Number(v).toLocaleString('en-US',{minimumFractionDigits:places,maximumFractionDigits:places})
const fmt = x => x==null||x===''?'—':number(x,x<10?2:1)
const median = xs => {const a=[...xs].map(Number).sort((a,b)=>a-b);return a.length?(a[(a.length-1)>>1]+a[a.length>>1])/2:null}
const geo = xs => Math.exp(xs.reduce((a,x)=>a+Math.log(x),0)/xs.length)
const sign = x => x>0?'+':x<0?'−':''
const displayChange = change => Math.abs(change)<.05?'0.0%':sign(change)+number(Math.abs(change))+'%'
const setting = () => state.stat==='median_ms'?'median':'p95'
const measured = (r,e) => r.ed[e]?.[state.stat]
const allMarks = rows => rows.filter(r=>['primary','additional','targeted'].includes(r.kind))
const above = rows => allMarks(rows).filter(r=>r.ed.stock?.median_ms>100)
const nameOf = e => names[e] || e
function pickTrack(i){return `style="--fill:${fills[lanes.indexOf(columns[i])]}"`}
function options(id,items,selected){
 const node=$(id)
 node.innerHTML=items.map(([v,t])=>`<option value="${esc(v)}">${esc(t)}</option>`).join('')
 if(items.some(([v])=>v===selected))node.value=selected
 return node.value
}
function hero(){
 const rows=above(data.primary)
 const dates=[...new Set(data.profiles.map(p=>p.start.slice(0,10)))].sort()
 const day=t=>new Date(t+'T00:00Z').toLocaleDateString('en-GB',{day:'numeric',month:'short',year:'numeric',timeZone:'UTC'})
 $('when').textContent=day(dates[0])+(dates.length>1?' – '+day(dates.at(-1)):'')+' UTC'
 const ratio=(e,base)=>geo(rows.map(r=>measured(r,e)/measured(r,base)))
 const words=f=>number(Math.abs(100*(1-f)),1)+'% '+(f>1?'higher':'lower')
 if(!rows.length){$('lead').textContent='Awaiting a complete comparison.';return}
 $('lead').innerHTML=`With the same Docker CLI, Fast’s ${setting()} times were <b>${words(ratio('fast','stock'))}</b> than stock and <b>${words(ratio('fast','shim'))}</b> than the earlier custom setup. Using Fast’s resident client, times were <b>${words(ratio('resident','stock'))}</b> than stock.`
 $('scope').textContent=`${rows.length} shared operations above 100 ms originally and again at the stock median.`
 $('scores').innerHTML=lanes.map((e,i)=>{
   const hits=rows.filter(r=>measured(r,e)<100).length
   const sorted=[...rows].sort((a,b)=>measured(a,'resident')-measured(b,'resident'))
   const tiles=sorted.map(r=>`<i class="${measured(r,e)<100?'hit':''}" title="${esc(r.title)} · ${fmt(measured(r,e))} ms"></i>`).join('')
   return `<div class="track" style="--fill:${tracks[i]}"><div class="trackname"><span class="dot"></span>${names[e]}</div><div class="trackline" aria-hidden="true">${tiles}</div><div class="score" aria-label="${hits} of ${rows.length}">${hits}<span>/ ${rows.length}</span></div></div>`
 }).join('')
 $('statmeaning').textContent=state.stat==='median_ms'?'Median of 24 calls per operation.':'p95 is the second slowest of 24 calls.'
 document.querySelectorAll('[data-stat]').forEach(n=>n.setAttribute('aria-pressed',String(n.dataset.stat===state.stat)))
 const strict=rows.filter(r=>!['builds','layers'].includes(r.block)&&r.work!=='five-stats')
 const lean=geo(strict.map(r=>measured(r,'resident')/measured(r,'stock')))
 const misses=rows.filter(r=>measured(r,'resident')>=100).length
 const workflows=data.workflow?.length?'<button type="button" class="inline" data-target="workflow">Compare whole workflows →</button>':''
 $('context').innerHTML=`<p><b>Same CLI</b> · Stock, Custom and Fast all run Moby 29.10.2. The first three paths launch the same docker.exe for each Docker command. Percentages use the geometric mean of per-operation time ratios. ${workflows}</p><p><b>Resident client</b> · The fourth path keeps Fast’s Windows client open. Removing the one-shot memory snapshot and alternative build path leaves ${strict.length} cases with times ${words(lean)} than stock. <button type="button" data-target="miss" class="inline">See the ${misses} remaining cases →</button></p>`
}
function jump(scroll=false){
 const hash=location.hash.slice(1)
 if(['main','results'].includes(hash))return
 state.tab=tabs.includes(hash)?hash:'commands'
 state.set=defaults[state.tab]||''
 state.order='group'
 state.ref='stock'
 state.opened.clear()
 $('search').value=''
 document.querySelectorAll('#tabs a').forEach(n=>{
   const active=n.hash==='#'+state.tab
   n.classList.toggle('active',active)
   if(active)n.setAttribute('aria-current','page');else n.removeAttribute('aria-current')
 })
 setup()
 if(scroll)$('tabs').scrollIntoView()
}
function setup(){
 const tab=state.tab, command=tab==='commands', task=tab==='tasks', api=tab==='api', control=tab==='controls'
 if(control&&!data[state.set]?.length)state.set=data.workflow?.length?'workflow':'repeat'
 const labels={
  commands:'Select a row to inspect every call. Each bar starts at zero and scales to the slowest result in that row. Negative changes mean less time.',
  api:'These operations bypass both command-line clients. Each HTTP request opens a fresh named pipe. Batches report time through the last completed job. The second Fast profile is an independent replication.',
  tasks:'These Fast-only jobs have narrower capabilities than Docker containers. The HTTP controls use full Docker containers. Each case has 24 trials across two profiles. These results are outside the shared score.',
  controls:state.set==='repeat'?'These nine operations had a Fast CLI p95 over 5% higher than stock in the main study. Each path repeats each case 100 times in one fresh profile. Selection based on earlier slow results can make a repeat look better by chance. Compare p95s for repeatability.':'These scripts time the whole command sequence and reply validation on a ready engine. Each path ran 20 trials across two profiles. The headline scores exclude these results.',
  system:'Warm startup ends at the first successful list of containers. A separate profile per path measures resource use under six loads.',
  method:'Every measured profile used an isolated WSL 2 guest on persistent storage. The existing installations stayed separate.'
 }
 $('heading').innerHTML=`<h2>${command?'Command times':esc(modifiers[tab])}</h2><p>${labels[tab]}</p>`
 $('tools').hidden=!(command||task||api||control)
 $('refField').hidden=task
 $('total').innerHTML=''
 $('endnote').innerHTML=''
 if($('tools').hidden){draw();return}
 let sets
 if(command)sets=[['qualify','Stock above 100 ms'],['fixed','All 43 historical cases'],['primary','Primary 15'],['previous','Original 34'],['targeted','Network & volumes'],['same','Exclude stats & builds'],['miss','Resident ≥100 ms'],['slow','Fast CLI slower by >5%'],['all','All command cases'],['rate','Transfer rates'],['extra','Additional checks'],['component','Component timings']]
 if(api)sets=[['all','All API times'],['life','Lifecycle & execution'],['batch','Concurrent executions'],['oneshot','One-shot runs and phases']]
 if(task)sets=[['all','All Fast task cases'],['tasks','Offline tasks'],['peers','Service access'],['cycle','After restart']]
 if(control)sets=[['workflow','Whole workflows'],['repeat','100-trial repeat']].filter(([key])=>data[key]?.length)
 state.set=options('set',sets,state.set)
 let refids=api?shared:lanes
 if(control)refids=lanes.filter(e=>data[state.set]?.[0]?.ed[e])
 state.ref=options('ref',refids.map(e=>[e,nameOf(e)]),state.ref)
 const sort=[['group','Test group'],['slow','Slowest first'],['fast','Fastest first']]
 if(!task&&(!control||refids.includes('fast')))sort.push(['save','Fast CLI time saved'],['loss','Fast CLI regressions'])
 if(command)sort.push(['savere','Resident time saved'],['lossre','Resident regressions'])
 state.order=options('order',sort,state.order)
 draw()
}
function matchSet(r){
 const s=state.set,t=state.tab,w=r.work,k=r.kind
 if(s==='all'||t==='controls')return true
 if(t==='api'){
  const batch=/^api-exec-\d+-/.test(w)
  const one=w.startsWith('api-run-')
  return s==='batch'?batch:s==='oneshot'?one:!one&&!batch
 }
 if(t==='tasks')return r.block===s
 const goal=allMarks([r]).length&&r.ed.stock.median_ms>100
 return (s==='qualify'&&goal)||(s==='fixed'&&allMarks([r]).length)||
 (s==='same'&&goal&&!['layers','builds'].includes(r.block)&&w!=='five-stats')||
 (s==='miss'&&goal&&measured(r,'resident')>=100)||(s==='slow'&&measured(r,'fast')>measured(r,state.ref)*1.05)||
 (s==='previous'&&['primary','additional'].includes(k))||k===s
}
function uid(row){return row.cohort+'_'+row.block+'_'+row.work}
function tip(r){
 if(r.block==='api'&&r.work.startsWith('api-run-'))return 'One-shot true includes create, start, wait and removal. Phase rows describe the same request sequence.'
 if(r.block==='api'&&/^api-exec-\d/.test(r.work))return 'Concurrent execs start at a barrier. Each response and exit status is checked.'
 if(r.work.endsWith('-tar'))return 'Packing time is included in the resident build result above and is shown separately here.'
 if(r.work in extra)return extra[r.work]
 if(r.kind==='rate')return 'Full run, transfer and removal. Column values include container setup and teardown. Each byte count was verified.'
 if(r.block==='parallel'||r.work.startsWith('four-'))return 'One observation covers all four jobs through completion.'
 return ''
}
function cell(r,e,i,max,rate){
 const o=r.ed[e],base=r.ed[state.ref]
 const label=state.tab==='api'&&e==='resident'?'Repeat':short[e]
 const mobile=`<span class="mobile">${esc(label)}</span>`
 if(!o)return `<span class="v">${mobile}<span>—</span></span>`
 const val=rate?o.median_rate:measured(r,e)
 const ref=rate?base?.median_rate:measured(r,state.ref)
 let delta='&nbsp;',color=''
 if(e===state.ref&&columns.length>1)delta='Baseline'
 else if(ref){
   const change=100*(val/ref-1),test=rate?-change:change
   color=test<-5?'down':test>5?'up':''
   delta=displayChange(change)
 }else if(columns.length===1)delta=`${o.under_100} / ${o.n} &lt;100`
 return `<span class="v" ${pickTrack(i)}>${mobile}<span class="val">${fmt(val)}</span><span class="dt ${color}">${delta}</span><span class="bar" aria-hidden="true"><i style="width:${val/max*100}%"></i></span></span>`
}
function distribution(r){
 const all=columns.flatMap(e=>Object.values(r.ed[e]?.values||{}).flat())
 const upper=Math.max(...all)
 const axis=upper*1.04
 const pos=value=>(100*value/axis).toFixed(3)+'%'
 const ticks=[0,axis/2,axis].map((v,i)=>`<span style="left:${pos(v)}">${fmt(v)}${i===2?' ms':''}</span>`)
 let html=`<div class="dotchart" role="img" aria-label="Individual times in milliseconds with a solid line at the ${setting()}"><div class="dist axis"><div></div><div class="strip">${ticks.join('')}</div></div>`
 columns.forEach((e,i)=>{
   const o=r.ed[e];if(!o)return
   const threshold=axis>100?`<em style="left:${pos(100)}" title="100 ms"></em>`:''
   const dots=Object.entries(o.values).flatMap(([w,values])=>values.map((v,k)=>
       `<i style="left:${pos(v)};top:${21+(Number(w)-1)%4*19+((k%3)-1)*2}%" title="Wave ${w}, trial ${k+1} · ${number(v,3)} ms"></i>`)).join('')
   html+=`<div class="dist" ${pickTrack(i)}><div class="chartname"><span class="dot"></span>${esc(state.tab==='api'&&e==='resident'?'Fast repeat':nameOf(e))}</div><div class="strip">${threshold}${dots}<b style="left:${pos(measured(r,e))}"></b></div></div>`
 })
 return html+'</div>'
}
function details(r){
 const rows=columns.filter(e=>r.ed[e]).map(e=>{
  const op=r.ed[e]
  const waves=Object.values(op.waves).map(v=>fmt(v)).join(' · ')
  return `<tr><td>${esc(state.tab==='api'&&e==='resident'?'Fast repeat':nameOf(e))}</td><td>${op.n}</td><td>${fmt(op.best_ms)}</td><td>${fmt(op.median_ms)}</td><td>${fmt(op.p95_ms)}</td><td>${fmt(op.max_ms)}</td><td>${op.under_100}/${op.n}</td><td style="white-space:nowrap">${waves}</td></tr>`
 }).join('')
 const info=tip(r)
 return `<div class="detail" id="detail_${uid(r)}"><h3>${esc(r.title)}</h3>
 <p>${esc(info)} Each dot is a recorded time. The solid line marks the ${setting()}. A dashed line marks 100 ms when in range.</p>
 ${distribution(r)}
 <div class="scroll"><table><thead><tr><th>Path</th><th>Calls</th><th>Best</th><th>Median</th><th>p95</th><th>Max</th><th>&lt;100 ms</th><th>Median by wave, ms</th></tr></thead><tbody>${rows}</tbody></table></div>
 <p class="specific"><code>${esc(r.work)}</code> · All times in milliseconds. Use Export CSV to save each observation.</p></div>`
}
function draw(){
 const tab=state.tab, command=tab==='commands', api=tab==='api', control=tab==='controls', task=tab==='tasks'
 const host=$('resultsBody')
 host.innerHTML=''
 exportRows=[]
 $('export').disabled=false
 if(tab==='system'){systems();return}
 if(tab==='method'){method();return}
 columns=task?['resident']:control?lanes.filter(e=>data[state.set]?.[0]?.ed[e]):lanes
 host.style.setProperty('--number',columns.length)
 const needle=$('search').value.toLowerCase().trim().split(/\s+/)
 const setRows=(command||api)?data.primary.filter(r=>(r.block==='api')===api):task?data.task||[]:data[state.set]||[]
 const rate=command&&state.set==='rate'
 visible=setRows.filter(r=>matchSet(r)&&needle.every(w=>[r.title,r.work,data.sections[r.block]||''].join(' ').toLowerCase().includes(w)))
 const rank=r=>{
   const cur=task?'resident':api?'fast':control?columns.at(-1):'resident'
   const metric=e=>rate?r.ed[e]?.median_rate:measured(r,e)
   const fallback=metric(cur)??metric(columns[0])??0
   const dest=state.order.endsWith('re')?'resident':'fast'
   const diff=(metric(state.ref)??NaN)-(metric(dest)??NaN)
   if(['fast','slow'].includes(state.order))return fallback*(state.order==='slow'?-1:1)
   return Number.isNaN(diff)?Infinity:diff*(state.order.startsWith('save')?-1:1)*(rate?-1:1)
 }
 if(state.order!=='group')visible.sort((a,b)=>rank(a)-rank(b))
 let units=rate?'Median rate':setting()+' · milliseconds'
 $('total').innerHTML=`<span>${visible.length} ${visible.length===1?'operation':'operations'} · ${units}</span><span>${rate?'Higher is better':'Lower is better'} · ${task?'Shared scale for this selection':'Bars scale per row'}</span>`
 const maxForTasks=task?Math.max(...visible.map(r=>measured(r,'resident'))):0
 const titles=columns.map((e,i)=>`<span ${pickTrack(i)}><i class="dot"></i>${esc(api&&e==='resident'?'Fast repeat':nameOf(e))}</span>`).join('')
 let content=`<div class="tablehead"><span>Operation</span>${titles}</div>`
 let last=''
 for(const row of visible){
   const key=uid(row)
   const active=state.opened.has(key)
   const group=data.sections[row.block]||(state.set==='repeat'?'Repeated CLI calls':'Whole workflows')
   if(last!==group&&state.order==='group')content+=`<div class="section-label">${esc(group)}</div>`
   last=group
   const max=maxForTasks||Math.max(...columns.map(e=>(rate?row.ed[e]?.median_rate:measured(row,e))||0))
   const marker=rate?row.ed.stock.rate_unit:row.work==='five-stats'?'One-shot snapshot on resident':row.block==='builds'||row.block==='layers'?(!row.work.endsWith('-tar')?'Resident includes packing':'Packing only'):''
   const opTitle=`<span class="oper"><span class="arrow" aria-hidden="true">❯</span><span>${esc(row.title)}${marker?`<br><span class="hint">${esc(marker)}</span>`:''}</span></span>`
   const vals=columns.map((e,i)=>cell(row,e,i,max,rate)).join('')
   content+=`<div class="op ${active?'open':''}"><button type="button" class="opline" data-key="${key}" aria-expanded="${active}" aria-label="${esc(row.title)}. ${columns.filter(e=>row.ed[e]).map(e=>nameOf(e)+' '+(rate?fmt(row.ed[e].median_rate)+' '+row.ed[e].rate_unit:fmt(measured(row,e))+' ms')).join('. ')}. Show detail">${opTitle}${vals}</button>${active?details(row):''}</div>`
   columns.forEach(e=>{
     const op=row.ed[e]
     if(!op)return
     Object.entries(op.values).forEach(([wave,a])=>{
       a.forEach((v,j)=>exportRows.push({cohort:row.cohort,block:row.block,work:row.work,title:row.title,edition:e,wave,observation:j+1,ms:v,median_ms:op.median_ms,p95_ms:op.p95_ms,median_rate:op.median_rate||'',rate_unit:op.rate_unit||''}))
     })
   })
 }
 host.innerHTML=visible.length?content:'<div class="empty">No matching measurements. <button id="clear" type="button">Reset filters</button></div>'
 $('export').disabled=!exportRows.length
 if($('clear'))$('clear').onclick=()=>jump()
 if(rate)$('endnote').textContent='Rates use the median of measured transfer rates. The 200 MB case uses decimal megabytes. Other transfers use MiB. Expand a row to see the elapsed times.'
 else if(task)$('endnote').textContent='All measurements here use the resident client. The fraction under each time is the number of calls below 100 ms. Task images are prepared before warm cases. The by-tag variants resolve the image each time.'
 else if(api)$('endnote').textContent='The one-shot and exec phase times overlap the corresponding totals. Count each group once. The repeated Fast measurements use the same direct API driver with an idle resident client in the background.'
 else if(control)$('endnote').textContent=({
  repeat:'The repeat uses rank 95 of 100 calls. The main study uses rank 23 of 24. Results stay separate, and all original calls remain in the main comparison.',
  workflow:'A ready-engine inventory issues five queries. Each session creates a container, starts it, checks the runtime, uses three execs to write, read and remove data, stops the container, checks its exit and removes it. Timers include the whole sequence and reply validation.',
 })[state.set]||''
 else $('endnote').textContent='The 43 historical cases comprise 15 primary, 19 additional and nine network or volume cases. Only cases above 100 ms at the original and new stock median enter the headline. Fresh Docker version checks, transfer rates and component timings are outside that count. Color highlights changes larger than 5%.'
}
function comparisonTable(title,caption,rows,labels=lanes,units='ms'){
 const section=document.createElement('section')
 section.className='basic'
 const body=rows.filter(([key,vals])=>vals.some(v=>v!=null&&v!==''))
 if(!body.length)return
 section.innerHTML=`<h3>${esc(title)}</h3><p class="muted">${esc(caption)}</p><div class="scroll"><table><thead><tr><th>${esc(units)}</th>${labels.map(e=>`<th>${esc(nameOf(e))}</th>`).join('')}</tr></thead><tbody>${body.map(([key,vals,k=1])=>`<tr><td>${esc(key)}</td>${vals.map(v=>`<td>${number(v,k)}</td>`).join('')}</tr>`).join('')}</tbody></table></div>`
 $('resultsBody').append(section)
 body.forEach(([key,vals])=>exportRows.push({section:title,measurement:key,units,...Object.fromEntries(labels.map((e,i)=>[e,vals[i]??'']))}))
}
function systems(){
 const boot=[['warm-ready_ps_ms','Ready through first ps'],['warm-engine_ms','Engine only'],['warm-launch_ms','Through guest launch'],['stage-after-launch','Agent connection'],['stage-containerd','containerd startup'],['stage-docker','Docker daemon startup'],['stop_ms','Daemon stop'],['through_unload_ms','Stop through guest unload'],['image_import_ms','Local Alpine import'],['first_run_ms','First Docker echo']]
 const getter=(e,w)=>data.starts.find(s=>s.edition===e&&s.work===w)?.[state.stat]
 comparisonTable('Starting and stopping · '+setting(),'The WSL VM was running for all 24 warm reopens per path. Engine phases come from Wisp logs. Empty shutdown has 20 trials per path. Image import and first echo use the Docker CLI on four fresh profiles per path.',boot.map(([key,label])=>[label,lanes.map(e=>getter(e,key))]))
 const countMap={empty:'Empty',sleep1:'1 sleeping',sleep5:'5 sleeping',sleep20:'20 sleeping',memory64:'64 MiB shared memory',cpu50:'Half a CPU core'}
 function find(c,e,k){return data.memory.find(r=>r.case===c&&r.edition===e)?.[k]}
 const mem=(key,fmt)=>Object.entries(countMap).map(([id,label])=>[label,lanes.map(e=>find(id,e,key)),fmt])
 comparisonTable('Guest memory','Each path had one fresh profile, 10 seconds to settle and six 10-second windows, one per load. Each cell shows the median of 11 samples one second apart, including both endpoints. The Linux cgroup total includes file cache. Each profile is capped at 2 GiB.',mem('total_mib',1),lanes,'MiB')
 comparisonTable('Anonymous memory','Linux anonymous pages in the same cgroup. The totals above also include file cache, shared pages and kernel memory.',mem('anon_mib',1),lanes,'MiB')
 comparisonTable('Container supervisors','Combined proportional set size (PSS). This divides the cost of shared pages across the processes using them. These pages are already represented in guest memory.',mem('pss_mib',2),lanes,'MiB')
 comparisonTable('CPU use in Linux','Percent of one logical CPU. Includes the running service, engine and helpers. The CPU workload is limited to half a core.',mem('cpu_pct',2),lanes,'% of one core')
 const composition=[['empty','file_mib','Idle file cache'],['empty','agent_rss_mib','Linux agent RSS'],['empty','daemon_mib','Windows daemon, private'],['empty','client_mib','Resident client, private'],['sleep20','daemon_mib','Windows daemon, 20 services'],['sleep20','growth_mib','Guest growth at 20 services']]
 comparisonTable('Other memory counters','Private Windows working sets, Linux RSS and cgroup measurements have different accounting rules. Do not sum these rows.',composition.map(([id,key,title])=>[title,lanes.map(e=>find(id,e,key)),2]),lanes,'MiB')
 const primary=data.profiles.filter(p=>p.cohort==='primary')
 if(data.resource_totals?.length){
  const vals=key=>lanes.map(e=>median(data.resource_totals.filter(r=>r.edition===e).map(t=>t[key])))
  comparisonTable('CPU time across all workload blocks','Median accumulated CPU seconds across the four complete profiles per path. Includes setup, warmups and checks inside each block. Fresh docker.exe processes, plugins and the PowerShell host are outside these counters.',['guest_cpu_s','daemon_cpu_s','client_cpu_s'].map((key,i)=>[['Linux cgroup','Windows daemon','Resident Windows client'][i],vals(key).map((v,j)=>i===2&&j!==3?null:v),2]),lanes,'CPU seconds')
  comparisonTable('Memory during the main suite','The peak is the high-water mark for the guest cgroup. The last sample was recorded after the cache and layer tests.',[['Peak',vals('guest_peak_mib')],['At the end',vals('post_build_mib')]],lanes,'MiB')
 }
 const disk=[['initial_bytes','Before image load',1048576],['final_bytes','After full suite',1048576],['growth_mib','Increase during suite',1]]
 comparisonTable('Virtual disk length','Median apparent file length across four fresh profiles per path, before local image import and after the main suite. Sparse allocation and differing image layouts can change physical disk use.',disk.map(([key,title,d])=>[title,lanes.map(e=>median(primary.filter(r=>r.edition===e).map(p=>p[key]/d)))]),lanes,'MiB')
 $('endnote').textContent='The statistic switch applies to starting and stopping. Resource summaries stay fixed. Short samples are sensitive to background load. Component percentiles do not add up to the total.'
}
function method(){
 const h=data.platform,ps=data.profiles
 const compiler=ps.reduce((t,p)=>t+Number(p.compiler_samples),0),count=ps.reduce((t,p)=>t+Number(p.n),0)
 const entries=shared.map(e=>{const v=data.versions[e];return `<li><strong>${names[e]}</strong> · <code>${esc(v.commit.slice(0,12))}${v.commit.includes('dirty')?' (local changes)':''}</code>, distro ${v.distro}, runtime <code>${v.runtime}</code>.</li>`}).join('')
 $('resultsBody').innerHTML=`<article class="text">
 <h3>One machine, three artifact sets</h3>
 <p>${esc(h.cpu)}, ${h.logical_cores} logical processors, ${h.installed_gib} GiB visible memory. Windows ${esc(h.build)}, ${esc(h.wsl.join(', '))}. The disposable profiles ran on the internal NVMe disk. All three used the same Docker CLI, Compose and Buildx files.</p>
 <ul>${entries}<li><strong>Resident</strong> · The same Fast disk and daemon. Start with <code>Start-WispFast -FastDisk</code> and use <code>Invoke-WispFast</code> in that PowerShell session. Compose still launches its plugin.</li></ul>
 <h3>Which measurements count?</h3>
 <p>The main study has four balanced waves, each with a fresh guest per path. Every path occupied each position once. Each of the 24 measured calls comes after warmup. A median uses the middle two observations. The p95 is the nearest rank, the second slowest of 24. Up to one miss can coexist with a p95 below 100 ms.</p>
 <p>The headline uses the historical operations above 100 ms that are still above 100 ms at the new stock median. Direct API phases, extra controls, transfer rates and Fast tasks appear separately. The score uses strict thresholds before rounding. Each operation has equal weight in the geometric mean of elapsed-time ratios. It describes these cases collectively. Your own mix can differ.</p>
 <h3>Engine and client work</h3>
 <p>Official Docker results start at process launch and include reading the response and waiting for exit. Resident results time the PowerShell call with a connected client. Buildx loads Docker results. Resident builds include packing the directory. All paths include container creation and removal for one-shot jobs. The four-way result is time through the last job.</p>
 <p>Memory stats in the resident path read one snapshot. Docker’s standard client collects a CPU interval too. That time difference is real for a memory lookup but does not establish a faster CPU sample. Warm tasks have no Docker identity, lifecycle events or general-purpose networking.</p>
 <h3>Checks and limits</h3>
 <p>${number(count,0)} measured rows across ${ps.length} fresh profiles, including nested component timings and supplemental controls. The harness verifies runtime identities, task exits, data checksums, service replies and build outputs. Failed or incomplete attempts and all warmups stay outside the scores. The host monitor saw ${compiler} one-second samples with compiler processes. No timings were trimmed.</p>
 <p>Every profile used an isolated network namespace with nftables. The two older versions needed an external wrapper to provide isolation. Local fixtures remove registry and internet variation. This study covers the engine and clients on this PC. It does not measure internet pulls, desktop UI performance or a forced WSL shutdown.</p>
 <p>The follow-up checks the nine cases where Fast CLI’s p95 was over 5% higher than stock. These cases were selected for slow results, so random variation can make their repeat results look better. The follow-up has one profile per path with 100 calls per case. It does not change the main scores.</p>
 <p>Each resource profile had a clean restart after its six load windows. Checks covered the flushed volume, Docker identities and network aliases. These checks cover orderly shutdown only.</p>
 <p>Choose Export CSV here for the profile ledger. On any operations page the same button saves the filtered raw positive-round times. The companion archive includes the source harness and full data.</p></article>`
 exportRows=ps
}
function download(){
 if(!exportRows.length)return
 const keys=[...new Set(exportRows.flatMap(Object.keys))]
 const text=[keys,...exportRows.map(r=>keys.map(k=>r[k]??''))].map(a=>a.map(v=>'"'+String(v).replaceAll('"','""')+'"').join(',')).join('\r\n')+'\r\n'
 const url=URL.createObjectURL(new Blob([text],{type:'text/csv;charset=utf-8'}))
 const a=document.createElement('a');a.href=url;a.download='wisp-'+state.tab+'-'+(state.set||setting())+'.csv';a.click()
 setTimeout(()=>URL.revokeObjectURL(url),2000)
}
document.querySelectorAll('[data-stat]').forEach(x=>x.onclick=()=>{state.stat=x.dataset.stat;hero();draw()})
$('set').onchange=()=>{state.set=$('set').value;state.order='group';setup()}
$('ref').onchange=()=>{state.ref=$('ref').value;draw()}
$('order').onchange=()=>{state.order=$('order').value;draw()}
$('search').oninput=draw
$('resultsBody').onclick=event=>{
 const button=event.target.closest('.opline')
 if(!button)return
 const key=button.dataset.key
 const opening=!state.opened.has(key)
 if(opening){
  state.opened.add(key)
  button.insertAdjacentHTML('afterend',details(visible.find(r=>uid(r)===key)))
 }else{
  state.opened.delete(key)
  $('detail_'+key).remove()
 }
 button.parentElement.classList.toggle('open',opening)
 button.setAttribute('aria-expanded',String(opening))
}
$('export').onclick=download
$('context').onclick=event=>{
 const target=event.target.dataset.target
 if(!target)return
 history.replaceState(null,'',target==='workflow'?'#controls':'#commands')
 jump(false)
 state.set=target
 setup()
 $('tabs').scrollIntoView()
 $('set').focus({preventScroll:true})
}
window.addEventListener('hashchange',()=>jump(true))
hero()
jump(tabs.includes(location.hash.slice(1)))
