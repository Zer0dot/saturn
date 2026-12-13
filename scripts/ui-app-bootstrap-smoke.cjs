// Real compiled App against serve-ui-production-test.py, not Gallery fixtures.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');
(async () => {
  const base = new URL(process.env.UI_PRODUCTION_URL || 'http://127.0.0.1:8140/');
  assert.ok(['127.0.0.1', 'localhost'].includes(base.hostname), 'test control may reach only an isolated loopback server');
  const browser = await chromium.launch({ headless: true, ...(process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {}) });
  const control = async (context, payload) => {
    const response = await context.request.post(new URL('/__test/control', base).href, { data: payload });
    assert.equal(response.status(), 200);
  };
  const state = async context => (await context.request.get(new URL('/__test/state', base).href)).json();
  const context = async () => {
    const ctx = await browser.newContext({ timezoneId: 'UTC' });
    await ctx.routeWebSocket('**/ws', socket => {
      socket.send(JSON.stringify({type:'welcome',user_id:'test-user',positions:[],users:[]}));
      socket.onMessage(() => {});
    });
    return ctx;
  };
  try {
    // Default/rollback view still uses the one existing authenticated bootstrap.
    let ctx = await context();
    await control(ctx, {reset:true});
    let page = await ctx.newPage(); const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    const nodesOnly = [];
    page.on("request", request => {
      const url = new URL(request.url());
      if (url.pathname === "/api/v1/graph") nodesOnly.push(url.searchParams.get("nodes_only"));
    });
    await page.goto(base.href);
    await page.locator('#canvas').waitFor();
    await page.waitForFunction(() => document.body.innerText.includes('Atlas'));
    await page.waitForTimeout(150);
    let snapshot = await state(ctx);
    assert.equal(await page.locator('[data-production-ui]').count(), 0, 'legacy default is not replaced');
    assert.equal(await page.locator('html[data-ui-gallery]').count(), 0, 'no fixture bypass marker');
    assert.equal(snapshot.requests.filter(r => r.path === '/me').length, 1, 'one auth probe');
    assert.equal(snapshot.requests.filter(r => r.path === '/graph').length, 1, 'one graph bootstrap');
    assert.equal(snapshot.sse_active, 1, 'one real EventSource transport');
    assert.equal(snapshot.sse_total, 1, 'no duplicate SSE setup');
    assert.deepEqual(snapshot.unexpected, [], 'all bootstrap API contracts are explicit');
    assert.deepEqual(errors, []);
    // One shipped bundle supports both routes; removing the opt-in and fully
    // reloading restores legacy without a rebuild or a different backend.
    const switched = new URL(base); switched.searchParams.set('ui-production', '1');
    await page.goto(switched.href);
    await page.locator('[data-production-ui="opt-in"]').waitFor();
    assert.equal(await page.locator('#canvas').count(), 0);
    await page.goto(base.href);
    await page.locator('#canvas').waitFor();
    assert.equal(await page.locator('[data-production-ui]').count(), 0);
    snapshot = await state(ctx);
    assert.equal(snapshot.requests.filter(r => r.path === '/me').length, 3,
      'one auth bootstrap per full navigation, not two Apps');
    assert.equal(snapshot.requests.filter(r => r.path === '/graph').length, 3);
    assert.deepEqual(nodesOnly, [null, "true", null], "only the production shell skips historical edges");
    assert.deepEqual(snapshot.unexpected, []);
    assert.deepEqual(errors, []);
    await ctx.close();
    // A query flag must never authorize a user. No graph/SSE before /me succeeds.
    ctx = await context();
    await control(ctx, {reset:true,authenticated:false});
    page = await ctx.newPage(); const authErrors = [];
    page.on('pageerror', error => authErrors.push(error.message));
    const optin = new URL(base); optin.searchParams.set('ui-production', '1');
    await Promise.all([
      page.waitForResponse(r => new URL(r.url()).pathname === '/api/v1/me' && r.status() === 401),
      page.goto(optin.href),
    ]);
    await page.waitForTimeout(150);
    snapshot = await state(ctx);
    assert.equal(snapshot.requests.filter(r => r.path === '/graph').length, 0);
    assert.equal(snapshot.sse_total, 0, 'no new SSE in unauthenticated session');
    assert.equal(await page.locator('[data-production-ui]').count(), 0, 'no authenticated UI mount');
    assert.deepEqual(authErrors, []);
    await ctx.close();
    console.log('PASS real App bootstrap: legacy default, same-bundle legacy→new→legacy toggle, no gallery marker, one auth/graph/SSE, opt-in cannot bypass authentication');
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exit(1); });
