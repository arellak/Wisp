// Optional offline UI check. Point NODE_PATH at a Playwright Core installation with Chromium.
const {join,resolve} = require('node:path')
const {pathToFileURL} = require('node:url')
const fs = require('node:fs')
const assert = require('node:assert/strict')
const {chromium} = require(process.env.WISP_REPORT_PLAYWRIGHT || 'playwright-core')
const target = resolve(process.argv[2] || join(__dirname, '..', 'index.html'))
const html = fs.readFileSync(target, 'utf8')
const model = JSON.parse(html.split('<script id="data" type="application/json">')[1].split('</script>')[0])
const preview = process.argv.includes('--preview')
const order = ['stock','shim','fast','resident']
const rows = model.primary.filter(r => ['primary','additional','targeted'].includes(r.kind))
assert.equal(rows.length,43)
const med = x => (x[Math.floor((x.length-1)/2)]+x[Math.floor(x.length/2)])/2
const percentile = (a,p) => a[Math.ceil(a.length*p)-1]
let checked=0
for(const key of ['primary','task','workflow','repeat']){
 for(const r of model[key]||[]){
  for(const [e,v] of Object.entries(r.ed)){
   const samples=Object.values(v.values).flat().sort((a,b)=>a-b)
   assert.ok(samples.every(x=>Number.isFinite(x)&&x>0))
   if(!preview)assert.equal(samples.length,{primary:24,task:24,workflow:20,repeat:100}[key])
   assert.equal(v.median_ms,med(samples))
   assert.equal(v.p95_ms,percentile(samples,0.95))
   assert.equal(v.under_100,samples.filter(x=>x<100).length)
   for(const [w,arr] of Object.entries(v.values))assert.equal(v.waves[w],med([...arr].sort((a,b)=>a-b)))
   checked++
  }
 }
}
console.log('Recomputed',checked,'series from standalone data')
async function main(){
 const browser=await chromium.launch({headless:true})
 const reports=[]
 try {
  for(const width of [1440,1024,768,390,320]){
   const context=await browser.newContext({viewport:{width,height:width>=768?1050:845},offline:true})
   const page=await context.newPage()
   page.setDefaultTimeout(7500)
   page.on('pageerror',err=>reports.push(String(err)))
   page.on('request',req=>{if(!req.url().startsWith('file:')&&!req.url().startsWith('blob:'))reports.push(req.url())})
   await page.goto(pathToFileURL(target).href)
   await page.locator('#scores .track').first().waitFor()
   const dimensions=async where=>{
    const over=await page.evaluate(()=>[document.documentElement.scrollWidth,
      [...document.querySelectorAll('.oper,.v,.track,.score,.opline')].filter(s=>s.clientWidth>0&&s.scrollWidth>s.clientWidth+1).slice(0,5).map(s=>[s.className,s.textContent,s.scrollWidth,s.clientWidth])])
    assert.ok(over[0]<=width,where+' overflow '+over[0]+' width '+width)
    assert.deepEqual(over[1],[],where+' content '+JSON.stringify(over[1])+' width '+width)
   }
   await dimensions('commands')
   if([1440,390,320].includes(width))await page.screenshot({path:join(__dirname,'preview-'+width+'.png')})
   if(model.workflow?.length){
    await page.locator('[data-target=workflow]').click()
    assert.equal(await page.locator('.opline').count(),3)
   }
   await page.locator('[data-target=miss]').click()
   assert.equal(await page.locator('.opline').count(),rows.filter(r=>r.ed.stock.median_ms>100&&r.ed.resident.median_ms>=100).length)
   await page.locator('#set').selectOption('qualify')
   const count=rows.filter(r=>r.ed.stock.median_ms>100).length
   for(const stat of ['p95_ms','median_ms']){
    await page.locator('[data-stat="'+stat+'"]').click()
    const totals=await page.locator('#scores .score').allTextContents()
    assert.deepEqual(totals,order.map(e=>rows.filter(r=>r.ed.stock.median_ms>100&&r.ed[e][stat]<100).length+'/ '+count))
    const cells=await page.locator('.opline').evaluateAll(nodes=>nodes.map(n=>[n.dataset.key,[...n.querySelectorAll('.val')].map(t=>t.textContent)]))
    assert.equal(cells.length,count)
    for(const [id,vals] of cells){
     const r=rows.find(x=>id===[x.cohort,x.block,x.work].join('_'))
     assert.ok(r,id)
     assert.deepEqual(vals,order.map(e=>{const x=r.ed[e][stat],d=x<10?2:1;return x.toLocaleString('en-US',{minimumFractionDigits:d,maximumFractionDigits:d})}))
    }
   }
   await page.locator('#ref').selectOption('shim')
   await page.locator('#search').fill('exec echo')
   assert.equal(await page.locator('.opline').count(),1)
   await page.locator('.opline').first().click()
   assert.equal(await page.locator('.detail tbody tr').count(),4)
   await dimensions('open')
   if(width===1440){
     await page.locator('.opline').first().evaluate(n=>n.scrollIntoView({block:'center'}))
     await page.screenshot({path:join(__dirname,'preview-detail.png')})
     const [d]=await Promise.all([page.waitForEvent('download'),page.locator('#export').click()])
     const csv=fs.readFileSync(await d.path(),'utf8')
     assert.equal(csv.trim().split('\n').length,1+Object.values(rows.find(r=>r.work==='exec-echo').ed).reduce((s,e)=>s+e.n,0))
     await d.delete()
   }
   await page.locator('#search').fill('nonexistent__')
   assert.equal(await page.locator('#clear').count(),1)
   await page.locator('#clear').click()
   for(const tab of ['commands','api','tasks','system','controls','method']){
    if(tab==='tasks'&&!model.task)continue
    if(tab==='controls'&&!model.workflow?.length&&!model.repeat?.length)continue
    await page.locator('#tabs [href="#'+tab+'"]').click()
    await page.locator('#tabs a.active[href="#'+tab+'"]').waitFor()
    await dimensions(tab)
    if(tab==='method'){assert.ok((await page.locator('.text p').count())>3);continue}
    if(tab==='system'){assert.ok((await page.locator('.basic table').count())>0);continue}
    const options=await page.locator('#set option').evaluateAll(ns=>ns.map(n=>n.value))
    assert.ok(options.length,tab)
    if(tab==='controls')assert.deepEqual(options,['workflow','repeat'].filter(k=>model[k]?.length))
    for(const value of options){
      await page.locator('#set').selectOption(value)
      await dimensions(tab+' '+value)
      const n=await page.locator('.opline').count()
      if(!n){assert.ok(['slow','miss'].includes(value),tab+' '+value);continue}
      if(tab==='controls'){
       assert.equal(n,value==='workflow'?3:9)
       assert.equal(await page.locator('.opline').first().locator('.val').count(),value==='workflow'?4:2)
      }
      const first=page.locator('.opline').first()
      if(await first.getAttribute('aria-expanded')==='false')await first.click()
      await dimensions('expanded '+tab+' '+value)
      assert.ok((await page.locator('.detail tbody').count())>0)
      await first.click()
      if(width===1440){
       for(const menu of ['order','ref']){
        if(await page.locator('#'+menu).isHidden())continue
        const options=await page.locator('#'+menu+' option').evaluateAll(ns=>ns.map(n=>n.value))
        for(const v of [...options,options[0]])await page.locator('#'+menu).selectOption(v)
       }
      }
    }
   }
   await context.close()
   assert.deepEqual(reports,[])
   console.log('Verified offline UI at',width)
  }
 }finally{await browser.close()}
}
main().catch(e=>{console.error(e);process.exitCode=1})
