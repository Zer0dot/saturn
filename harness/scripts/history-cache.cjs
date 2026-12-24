// Run against an isolated saturnctl instance and its built visualizer.
// HARNESS_DIR=/scratch VIZ_URL=https://localhost:18131 NODE_PATH=/path/to/node_modules node harness/scripts/history-cache.cjs
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {chromium} = require('playwright');

async function main() {
  const dir = path.resolve(process.env.HARNESS_DIR);
  const url = new URL(process.env.VIZ_URL);
  assert(['localhost', '127.0.0.1'].includes(url.hostname), 'isolated loopback visualizer required');
  const config = fs.readFileSync(path.join(dir, 'saturn.toml'), 'utf8');
  assert(config.includes('[models.mock]') && config.includes('enabled = false'), 'saturnctl mock fixture required');
  const harness = JSON.parse(fs.readFileSync(path.join(dir, 'harness.json')));
  const browser = await chromium.launch({headless: true, args: ['--no-sandbox']});
  try {
    const context = await browser.newContext({ignoreHTTPSErrors: true, viewport: {width: 1440, height: 1000}});
    const [name, ...cookie] = harness.cookie.split('=');
    await context.addCookies([{name, value: cookie.join('='), url: url.origin, httpOnly: true, secure: url.protocol === 'https:'}]);
    await context.addInitScript(() => {
      localStorage.setItem('saturn_viz_tutorial_v2', JSON.stringify({completed: true}));
      window.historySources = [];
      const Native = window.EventSource;
      window.EventSource = class extends Native {
        constructor(...args) { super(...args); window.historySources.push(this); }
      };
    });
    const api = async (method, endpoint, data) => {
      const response = await context.request.fetch(`${url.origin}/api/v1/${endpoint}`, {method, data});
      assert(response.ok(), `${method} ${endpoint}: ${response.status()}`);
      return response.status() === 204 ? null : response.json();
    };
    const suffix = Date.now();
    const create = async label => api('POST', 'agents', {title: `${label}-${suffix}`, model: 'mock'});
    const a = await create('HistoryCache');
    const b = await create('HistoryEmpty');
    const seed = (agent, count, oversized = false) => {
      execFileSync('python3', ['-c', `
import json, sqlite3, sys, uuid
conn = sqlite3.connect(sys.argv[1])
for i in range(int(sys.argv[3])):
    text = ('Oversized history payload ' + 'x' * (5 * 1024 * 1024)) if sys.argv[4] == 'yes' else ('History probe %d ' % i + 'measured payload ' * 100)
    message = {'role': 'Assistant', 'content': [{'Text': text}]}
    conn.execute('INSERT INTO agent_history (id,agent_id,message_json,from_label,created_at) VALUES (?,?,?,?,?)', (str(uuid.uuid4()),sys.argv[2],json.dumps(message),'self',1700000000+i))
conn.commit()
`, path.join(dir, 'data/saturn.db'), agent.id, String(count), oversized ? 'yes' : 'no']);
    };
    seed(a, 240);
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const responses = [];
    const tasks = [];
    page.on('response', response => {
      if (response.url().includes('/history?')) tasks.push((async () => responses.push({
        url: response.url(), bytes: (await response.body()).length, timing: response.request().timing(),
      }))());
    });
    const select = async agent => page.getByRole('button', {name: `Select agent ${agent.title}`, exact: true}).click();
    const history = () => page.locator('[id^="history-scroll-"]');
    const waitText = async text => page.waitForFunction(text => document.querySelector('[id^="history-scroll-"]')?.textContent.includes(text), text);
    const paint = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    const count = agent => responses.filter(response => response.url.includes(`/agents/${agent.id}/history?`)).length;
    await page.goto(url.origin);
    await page.getByRole('button', {name: `Select agent ${a.title}`, exact: true}).waitFor();
    await page.waitForFunction(() => window.historySources.at(-1)?.readyState === 1);
    const openToPaintMs = [];
    for (let i = 0; i < 5; i++) {
      const start = performance.now();
      await select(a); await waitText('History probe 239'); await paint();
      openToPaintMs.push(performance.now() - start);
      await select(b); await waitText('No history'); await paint();
    }
    await Promise.all(tasks);
    assert.equal(count(a), 1, 'revisits transfer no history');
    assert.equal(count(b), 1, 'empty histories are retained too');
    assert(responses.every(response => new URL(response.url).searchParams.get('limit') === '50'));
    const revisitBytes = responses.filter(response => response.url.includes(a.id)).reduce((sum, response) => sum + response.bytes, 0);

    await api('POST', `agents/${a.id}/inbox`, {payload: 'closed cache live append'});
    // Poll only this bounded test's real runtime turn, never a live operator stack.
    for (let i = 0; i < 100; i++) {
      const rows = await api('GET', `agents/${a.id}/history?limit=2&order=desc`);
      if (rows.some(row => JSON.stringify(row.content).includes('Acknowledged.'))) break;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    // SSE rows reach a closed chat only while it is among the last opened.
    await select(a); await waitText('closed cache live append'); await paint();
    assert.equal(count(a), 1, 'closed-agent appends stay fresh via SSE');

    for (let i = 0; i < 8 && !(await history().textContent()).includes('History probe 0 '); i++) {
      await history().evaluate(element => { element.scrollTop = 0; element.dispatchEvent(new Event('scroll')); });
      await page.waitForTimeout(150);
    }
    const text = await history().textContent();
    const indices = [...text.matchAll(/History probe (\d+) /g)].map(match => Number(match[1]));
    assert.deepEqual(indices, Array.from({length: 240}, (_, i) => i), 'older pages preserve every row in order');
    await Promise.all(tasks);
    const pages = responses.filter(response => response.url.includes(a.id));
    assert(pages.slice(1).every(response => new URL(response.url).searchParams.has('before_seq')), 'older ranges use stable cursors');
    const fullyLoaded = count(a);
    await select(b); await waitText('No history'); await select(a); await waitText('History probe 0 ');
    assert.equal(count(a), fullyLoaded, 'loaded older ranges survive navigation');

    await select(b); await waitText('No history');
    const rows = await api('GET', `agents/${a.id}/history?limit=500&order=asc`);
    const lastSeed = rows.find(row => JSON.stringify(row.content).includes('History probe 239 '));
    await api('POST', `agents/${a.id}/revert`, {from_seq: lastSeed.seq});
    await page.waitForTimeout(100);
    assert.equal(count(a), fullyLoaded, 'closed invalidations do not eagerly fetch');
    await select(a); await waitText('History probe 238 '); await paint();
    assert(!(await history().textContent()).includes('History probe 239 '));
    assert.equal(count(a), fullyLoaded + 1, 'revert refreshes only on access');

    await select(b); await waitText('No history');
    const beforeReconnectA = count(a), beforeReconnectB = count(b);
    await page.evaluate(() => {
      const source = window.historySources.at(-1);
      source.close(); source.dispatchEvent(new Event('error'));
    });
    await page.waitForFunction(() => window.historySources.length > 1 && window.historySources.at(-1).readyState === 1);
    await page.waitForTimeout(200); await Promise.all(tasks);
    assert.equal(count(a), beforeReconnectA, 'reconnect invalidates closed history lazily');
    assert.equal(count(b), beforeReconnectB + 1, 'reconnect refreshes the active history once');
    await select(a); await waitText('History probe 238 '); await paint();
    assert.equal(count(a), beforeReconnectA + 1);

    await select(b); await waitText('No history');
    const beforeCompaction = count(a);
    await api('POST', 'settings/model-context', {model: 'mock', max_tokens: 200000, compact_threshold: 5000, retain_percent: 10});
    await api('POST', `agents/${a.id}/inbox`, {payload: 'compact cache fixture'});
    let compacted = [];
    for (let i = 0; i < 200; i++) {
      compacted = await api('GET', `agents/${a.id}/history?limit=500&order=asc`);
      if (compacted.length < 100 && (await api('GET', `agents/${a.id}`)).status === 'idle') break;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    assert(compacted.length < 100, 'real mock-driven compaction rewrote history');
    assert.equal(count(a), beforeCompaction, 'closed compaction invalidates lazily');
    await select(a); await waitText('compact cache fixture'); await paint();
    assert.equal(count(a), beforeCompaction + 1, 'compaction refreshes the new sequence epoch');
    await api('DELETE', 'settings/model-context/mock');

    const slow = await create('HistorySlow'); seed(slow, 1);
    let release;
    let intercepted = 0;
    const gate = new Promise(resolve => { release = resolve; });
    await page.route(`**/agents/${slow.id}/history?*`, async route => {
      intercepted++;
      const response = await route.fetch(); await gate;
      await route.fulfill({response});
    });
    await select(slow);
    await page.waitForFunction(() => document.querySelector('[id^="history-scroll-"]')?.textContent.includes('Loading history'));
    await select(b); await waitText('No history'); await select(slow);
    release(); await waitText('History probe 0 '); await paint();
    assert.equal(intercepted, 1, 'navigation waiters coalesce the same in-flight page');
    await page.unroute(`**/agents/${slow.id}/history?*`);

    const large = await create('HistoryLarge'); seed(large, 1, true);
    await select(large); await waitText('Oversized history payload'); await paint();
    await select(b); await waitText('No history');
    await select(large); await waitText('Oversized history payload'); await paint();
    await Promise.all(tasks);
    assert.equal(count(large), 2, 'oversized history bypasses retention without truncation');

    await select(b); await waitText('No history');
    const beforeExpiry = count(slow);
    await page.evaluate(() => { const now = Date.now; Date.now = () => now() + 6 * 60 * 1000; });
    await select(slow); await waitText('History probe 0 '); await paint();
    await Promise.all(tasks);
    assert.equal(count(slow), beforeExpiry + 1, 'idle snapshots expire');
    assert.deepEqual(errors, [], 'no browser exceptions');
    console.log(JSON.stringify({head: process.env.CANDIDATE_HEAD || 'working-tree', fixture: '240 ~1.6KB rows, debug WASM, local mock runtime', openToPaintMs, revisitRequests: 1, revisitBytes, assertions: 'revisit/empty/live append/all older rows/revert/reconnect/compaction/coalescing/oversize/expiry', responses}, null, 2));
  } finally { await browser.close(); }
}
main().catch(error => { console.error(error); process.exitCode = 1; });
