'use strict';
// Compiled ?debug-transcript viewer against serve-ui-production-test.py: every stored row is
// reachable across exact page boundaries, large tool output is clipped but fully expandable,
// compaction/tool records stay labelled, only GETs are issued, and 401 shows no rows.
const assert = require('node:assert/strict');
const {chromium} = require('playwright-core');
const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
assert(['127.0.0.1','localhost'].includes(base.hostname));
const big = 'X'.repeat(60000) + 'END-OF-OUTPUT';
// Non-dense seqs (gaps are normal): 1..130 minus every 10th = 117 rows.
const seqs = Array.from({length:130}, (_, i) => i + 1).filter(s => s % 10);
const rows = seqs.map(seq => {
  const row = {role: seq % 2 ? 'User' : 'Assistant', created_at: seq, seq, from: seq % 2 ? 'user:test-user' : 'atlas',
    content: [{Text: `row ${seq}`}]};
  if (seq === 33) Object.assign(row, {role:'User', origin:'compaction', content:[{Text:'[COMPACTED HISTORY] summary'}]});
  if (seq === 64) Object.assign(row, {role:'Assistant', content:[{ToolCall:{call_id:'c64', fn_name:'bash', fn_arguments:{command:'cat big'}}}]});
  if (seq === 65) Object.assign(row, {role:'Tool', content:[{ToolResponse:{call_id:'c64', content:big}}]});
  return row;
});
(async () => {
  const browser = await chromium.launch({headless:true});
  const context = await browser.newContext({viewport:{width:1440,height:900}});
  const page = await context.newPage(), errors = [], requests = [];
  page.on('pageerror', error => errors.push(error.message));
  page.on('request', r => { if (r.url().includes('/api/')) requests.push(r.method() + ' ' + new URL(r.url()).pathname + new URL(r.url()).search); });
  const control = data => context.request.post(new URL('/__test/control', base).href, {data});
  try {
    await control({reset:true, history:{atlas:rows, juniper:[]}});
    await page.goto(new URL('?debug-transcript=atlas', base).href);
    const range = page.getByTestId('dt-range').first();
    const shown = () => page.$$eval('.dt-rows > li', li => li.map(e => Number(e.dataset.seq)));
    const older = page.getByRole('button', {name:'← Older'}).first();
    await page.waitForFunction(() => document.querySelectorAll('.dt-rows > li').length > 0);
    const seen = [];
    const pages = [];
    for (;;) {
      const s = await shown();
      pages.push([s[0], s.at(-1), s.length]); if (process.env.DEBUG) console.log(pages.at(-1), await range.textContent());
      seen.unshift(...s);
      if (await older.isDisabled()) break;
      const first = s[0];
      await older.click();
      await page.waitForFunction(f => { const li = document.querySelector('.dt-rows > li');
        return li ? Number(li.dataset.seq) < f : /No older stored rows/.test(document.querySelector('[data-testid=dt-range]')?.textContent || ''); }, first);
    }
    assert.deepEqual(seen, seqs, 'union of pages == every stored row, in order, no dup/gap');
    // Short page is not trusted as the start (server may skip corrupt rows); one empty probe ends it.
    assert.equal(pages.length, 4); assert.deepEqual(pages.map(p => p[2]), [50, 50, 17, 0]);
    assert.match(await range.textContent(), /No older stored rows · start of stored history/);
    assert.ok(await older.isDisabled());
    // Back to page 2: tool call/response with the large stored output.
    await page.getByRole('button', {name:'Newer →'}).first().click();
    await page.waitForFunction(() => document.querySelectorAll('.dt-rows > li').length === 17);
    await page.getByRole('button', {name:'Newer →'}).first().click();
    await page.waitForFunction(() => [...document.querySelectorAll('.dt-rows > li')].some(e => e.dataset.seq === '65'));
    const tool = page.locator('li[data-seq="65"] .dt-part[data-kind="ToolResponse"]');
    assert.match(await tool.locator('.dt-part-head').textContent(), /call_id c64/);
    let text = await tool.locator('pre').textContent();
    assert.equal(text.length, 2000, 'large output clipped by default');
    await tool.getByRole('button', {name:`Show all ${big.length} chars`}).click();
    text = await tool.locator('pre').textContent();
    assert.equal(text, big, 'full stored output after expand');
    assert.match(await page.locator('li[data-seq="64"] .dt-part[data-kind="ToolCall"] .dt-part-head').textContent(), /bash · call_id c64/);
    // seq 33 (compaction record) shares page 2 (19..74) with the tool records.
    assert.equal(await page.locator('li[data-seq="33"].dt-compaction .dt-badge').textContent(), 'COMPACTION BOUNDARY');
    await page.screenshot({path: (process.env.SCREENSHOT || '/tmp/dt.png').replace(/\.png$/, '-rows.png'), fullPage: false});
    // Jump to an exact seq: page ending at 20 (inclusive).
    await page.getByLabel('Jump to seq').fill('20');
    await page.getByRole('button', {name:'Jump'}).click();
    await page.waitForFunction(() => document.querySelector('.dt-rows > li:last-child')?.dataset.seq === '19');
    // Page size switch resets to latest.
    await page.getByLabel('Page size').selectOption('25');
    await page.waitForFunction(() => document.querySelectorAll('.dt-rows > li').length === 25);
    assert.equal((await shown()).at(-1), 129);
    const api = requests.filter(r => r.includes('/history'));
    assert(api.every(r => r.startsWith('GET ')), 'read-only: only GETs');
    assert(requests.every(r => r.startsWith('GET ')), 'no mutating API calls at all: ' + requests.filter(r => !r.startsWith('GET ')));
    assert(api.every(r => /limit=(51|26)&order=desc/.test(r)), 'limit+1 probe, desc: ' + api);
    // Authz: unauthenticated session shows the server error and no rows.
    await control({authenticated:false});
    await page.reload();
    await page.waitForSelector('.dt-error');
    assert.equal(await page.locator('.dt-rows > li').count(), 0);
    assert.match(await page.locator('.dt-body').textContent(), /401/);
    assert.deepEqual(errors, []);
    await page.screenshot({path: process.env.SCREENSHOT || '/tmp/dt-401.png'});
    console.log(JSON.stringify({ok:true, pages, rows:seen.length, requests:api.length}));
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exit(1); });
