// Run against a compiled ui-production client. No server, accounts or external tiles.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright-core');
const root = path.resolve(process.argv[2] || 'target/dx/saturn-app-client/debug/web/public');
const agent = (id, title) => ({ id, title, role: 'Test', status: 'idle' });
const atlas = agent('11111111-1111-4111-b111-111111111111', 'Atlas');
const beta = agent('22222222-2222-4222-b222-222222222222', 'Beta');
const viewer = { id: 'test-user', display_name: 'Viewer', created_at: 1, timezone: 'UTC' };
const scene = {
  scene_id: '33333333-3333-4333-b333-333333333333', agent_id: atlas.id, user_id: viewer.id,
  agent_title: atlas.title, revision: 1, title: 'Gramercy', placement: 'right', height: 530,
  status: 'active', resources: ['osm'],
  source: fs.readFileSync(path.join(__dirname, '../docs/examples/scenes/gramercy.js'), 'utf8'),
};
const data = {
  me: viewer, users: [viewer], graph: { nodes: [atlas, beta], edges: [] },
  [atlas.id]: atlas, [beta.id]: beta, work: { agents: [], edges: [] },
  'provider-keys': { openai: true }, models: { models: [] }, 'reasoning-effort': { value: 'medium' },
  'tier-models': { cheap: 'fake', normal: 'fake', powerful: 'fake', default_tier: 'normal', efforts: {} },
  'custom-providers': { providers: [] },
};
const reads = [];
const pixel = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=', 'base64');

async function fixture(route) {
  const url = new URL(route.request().url());
  if (url.origin !== 'https://saturn.invalid') return route.abort();
  const p = url.pathname;
  if (!p.startsWith('/api/')) {
    const file = path.join(root, p === '/' ? 'index.html' : p);
    return file.startsWith(root + path.sep) && fs.existsSync(file) && fs.statSync(file).isFile()
      ? route.fulfill({ path: file }) : route.abort();
  }
  const key = p.split('/').pop();
  if (key === 'resources') {
    reads.push(route.request().postDataJSON());
    return route.fulfill({ contentType: 'image/png', body: pixel });
  }
  if (key === 'scenes') {
    const { source, ...summary } = scene;
    const scenes = p.includes(atlas.id) && scene.status === 'active' ? [summary] : [];
    return route.fulfill({ json: { user_id: viewer.id, scenes } });
  }
  if (key === scene.scene_id) {
    if (scene.status === 'removed') return route.fulfill({ status: 404 });
    return (Number(url.searchParams.get('revision')) === scene.revision ||
       (url.searchParams.get('viewer') === viewer.id && Number(url.searchParams.get('known_revision')) === scene.revision))
      ? route.fulfill({ status: 204 }) : route.fulfill({ json: scene });
  }
  if (key === 'events') return route.fulfill({ status: 204 });
  return route.fulfill({ json: data[key] || [] });
}

async function run(browser) {
  const context = await browser.newContext({
    viewport: { width: 1540, height: 950 }, offline: true, serviceWorkers: 'block',
  });
  await context.routeWebSocket('**/ws', socket => socket.send(JSON.stringify({
    type: 'welcome', user_id: viewer.id, positions: [], users: [],
  })));
  let held;
  await context.route('**/*', async route => {
    if (new URL(route.request().url()).pathname.endsWith(scene.scene_id)) await held;
    return fixture(route);
  });
  const page = await context.newPage();
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.goto('https://saturn.invalid/?ui-production=1');
  const select = agent => page.locator('.ui-shell-agent-row').filter({ hasText: agent.title }).first().click();
  const button = name => page.getByRole('button', { name, exact: true });
  const approve = async () => { await button('Review sources').click(); await button('Load').click(); };
  const frame = page.locator('iframe.scene-surface:visible');
  const zoom = level => page.waitForFunction(level => Object.entries(localStorage).some(([k, v]) =>
    k.includes('saturn:scene:') && JSON.parse(v).state?.zoom === level), level);
  await page.evaluate(() => {
    addEventListener('message', event => {
      if (event.data instanceof ImageBitmap && Object.entries(localStorage).some(([k, v]) =>
          k.includes('saturn:scene:') && JSON.parse(v).state?.zoom === 17)) window.painted = true;
    });
  });
  await select(atlas);
  await approve();
  await page.waitForFunction(() => performance.getEntriesByType('resource').some(e => e.name.endsWith('/resources')));
  await frame.contentFrame().getByRole('button', { name: 'Zoom in' }).click();
  await zoom(17);
  await page.waitForFunction(() => window.painted);
  await select(beta);
  await frame.waitFor({ state: 'hidden' });
  await page.getByText('Gramercy', { exact: true }).waitFor({ state: 'hidden' });
  const before = reads.length;
  let resume;
  held = new Promise(resolve => { resume = resolve; });
  const revisit = page.waitForRequest(req => new URL(req.url()).pathname.endsWith(scene.scene_id));
  await select(atlas);
  const params = new URL((await revisit).url()).searchParams;
  assert.equal(params.get('known_revision'), '1');
  assert.equal(params.get('viewer'), viewer.id);
  const preview = page.locator('canvas.scene-still');
  await preview.waitFor();
  await page.waitForFunction(() => document.querySelector('canvas.scene-still')
    ?.getContext('2d').getImageData(5, 5, 1, 1).data[3] > 0);
  assert.equal(await page.locator('.scene-loading, .scene-network, iframe.scene-surface').count(), 0);
  assert.equal(reads.length, before);
  resume();
  await preview.waitFor({ state: 'hidden' });
  await frame.contentFrame().getByRole('button', { name: 'Zoom in' }).click();
  await zoom(18);
  scene.source += '\nscene.save({version:2});';
  scene.revision++;
  await button('Review sources').waitFor();
  assert.ok(reads.length && reads.every(read => read.revision === 1));
  await approve();
  await frame.waitFor();
  await button('Disable external data').click();
  await button('Review sources').waitFor();
  await select(beta);
  await button('Review sources').waitFor({ state: 'hidden' });
  const revoked = reads.length;
  await select(atlas);
  await button('Review sources').waitFor();
  assert.equal(reads.length, revoked);
  scene.status = 'removed';
  await page.getByText('Gramercy', { exact: true }).waitFor({ state: 'hidden' });
  assert.deepEqual(errors, []);
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM });
  try { await run(browser); } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
