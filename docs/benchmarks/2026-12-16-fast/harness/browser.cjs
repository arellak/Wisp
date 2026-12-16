// Optional, offline browser regression checks. Supply an existing Playwright installation.
const { chromium } = require(process.env.WISP_REPORT_PLAYWRIGHT || 'playwright-core')
const { pathToFileURL } = require('node:url')
const { resolve } = require('node:path')
const assert = require('node:assert/strict')
const file = resolve(process.argv[2] || resolve(__dirname, '../index.html'))
const url = pathToFileURL(file).href
function stat(values, tail) {
  const x = values.slice().sort((a,b)=>a-b)
  assert.equal(x.length, 24)
  return tail ? x[22] : (x[11] + x[12]) / 2
}
async function run() {
  const browser = await chromium.launch({ headless:true })
  try {
    const errors = []
    for (const width of [1400, 390]) {
      const page = await browser.newPage({ viewport:{ width, height:885 }, offline:true })
      page.on('pageerror', err=>errors.push(err.message))
      page.on('request', request=>{if(request.url() !== url) errors.push('Unexpected request')})
      await page.goto(url)
      const rows = await page.locator('#data').evaluate(el=>JSON.parse(el.textContent).rows)
      const original = rows.filter(r=>r.group==='Original 43')
      const list = page.locator('#rows details.case')
      assert.equal(rows.length, 144)
      assert.equal(original.length, 43)
      assert.equal(await list.count(), rows.length)
      async function checkScore(tail) {
        for (const [id,k] of [['oldScore','b'],['newScore','a']]) {
          const n = original.filter(r=>stat(r[k],tail) < 100).length
          assert.equal(await page.locator('#'+id).textContent(), String(n))
        }
        assert.equal(await page.evaluate(()=>document.body.scrollWidth <= innerWidth+1),true)
      }
      await checkScore(false)
      if (process.argv[3]) await page.screenshot({path:resolve(process.argv[3], 'comparison-'+width+'.png')})
      await page.getByRole('button',{name:/Original 43/}).click()
      assert.equal(await list.count(),43)
      await page.selectOption('#view','over')
      const n = original.filter(r=>stat(r.b,false)>100).length
      assert.equal(await list.count(),n)
      await page.click('#p95')
      await checkScore(true)
      assert.equal(await list.count(),n)
      await page.click('#reset')
      await page.click('#median')
      const buttons = page.locator('#areas button')
      assert.equal(await buttons.count(),3)
      for (const tail of [false,true]) {
        await page.click(tail ? '#p95' : '#median')
        for (const button of await buttons.all()) {
          const area = await button.getAttribute('value')
          const selected = rows.filter(r=>r.area===area && stat(r.b,false)>100)
          const product = selected.reduce((p,r)=>p*stat(r.a,tail)/stat(r.b,tail),1)
          const saved = 100*(1-Math.pow(product,1/selected.length))
          assert.ok(selected.length > 0)
          const shown = await button.locator('strong').innerText()
          assert.ok(Math.abs(parseFloat(shown.replace('−','-'))-saved) <= 0.051)
          await button.click()
          assert.equal(await list.count(),selected.length)
          await checkScore(tail)
          await button.click()
          assert.equal(await list.count(),rows.length)
        }
        await page.selectOption('#view','faster4')
        assert.equal(await list.count(),rows.filter(r=>r.wave.every(x=>x>=5)).length)
        await page.selectOption('#view','slower4')
        assert.equal(await list.count(),rows.filter(r=>r.wave.every(x=>x<=-5)).length)
        await page.click('#reset')
      }
      await page.click('#median')
      await page.fill('#search','session-published')
      assert.equal(await list.count(),1)
      await list.locator('summary').first().click()
      await list.locator('.raw summary').click()
      assert.ok((await list.locator('.raw').innerText()).includes(rows.find(r=>r.key.endsWith('/session-published')).a.join(', ')))
      await checkScore(false)
      await page.fill('#search','no-case-like-this')
      assert.equal(await list.count(),0)
      await page.click('#reset')
      await page.selectOption('#sort','regress')
      assert.equal(await list.count(),144)
      await checkScore(false)
      await page.close()
      console.log(width,'passed')
    }
    assert.deepEqual(errors,[])
  } finally { await browser.close() }
}
run().catch(e=>{ console.error(e);process.exitCode=1 })
