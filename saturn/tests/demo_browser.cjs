/* Real Chromium proof of supported opaque-preview transport. Requires `npm install playwright`
 * and `npx playwright install chromium`. Run from runtime root: node tests/demo_browser.cjs.
 * Local fixture tests HTTP transport, NOT namespace isolation; packaged-worker gates are separate.
 */
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {spawn} = require('node:child_process');
const {chromium} = require('playwright');

(async () => {
  let fixture;
  let browser;
  let temporary;
  try {
    const infoArg = process.argv.indexOf('--info');
    let infoFile;
    if (infoArg >= 0) infoFile = process.argv[infoArg + 1];
    else {
      temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'saturn-demo-browser-'));
      infoFile = path.join(temporary, 'fixture.json');
      fixture = spawn('cargo', ['test', '--no-default-features', '--lib', 'api::demos::tests::browser_fixture', '--', '--ignored', '--nocapture'], {
        detached: true, env: {...process.env, CARGO_INCREMENTAL: '0', CARGO_PROFILE_DEV_DEBUG: '0', CARGO_PROFILE_TEST_DEBUG: '0', SATURN_DEMO_FIXTURE_INFO: infoFile}, stdio: ['ignore', 'inherit', 'inherit']
      });
      const deadline = Date.now() + 120000;
      while (!fs.existsSync(infoFile)) {
        if (fixture.exitCode !== null || Date.now() > deadline) throw Error('Browser fixture did not start');
        await new Promise(resolve => setTimeout(resolve, 100));
      }
    }
    const info = JSON.parse(fs.readFileSync(infoFile, 'utf8'));
    browser = await chromium.launch({headless: true, args: ['--no-sandbox', '--host-resolver-rules=MAP preview.saturn.test 127.0.0.1', '--no-proxy-server']});
    const evidence = {browser: browser.version(), transport: [], boundary: 'local test fixture; no namespace claim'};
    for (const host of ['localhost', 'preview.saturn.test']) {
      const origin = `http://${host}:${info.port}`;
      const context = await browser.newContext();
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', error => errors.push(String(error)));
      await page.goto(origin + '/health');
      const login = await page.evaluate(async () => (await fetch('/api/v1/login', {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify({display_name: 'browser-' + location.hostname, existing: true})})).status);
      assert.equal(login, 200);
      const viewerPath = `/api/v1/demos/${info.id}/view`;
      assert.equal(await page.evaluate(async url => (await fetch(url)).status, viewerPath), 403, 'Ordinary login cannot open viewer');
      assert.equal(await page.evaluate(async token => (await fetch('/api/v1/operator/session', {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify({token})})).status, info.token), 204);
      const cookies = await context.cookies(origin + '/api/v1/agents');
      const operator = cookies.find(cookie => cookie.name === 'saturn_operator');
      assert.ok(operator?.httpOnly); assert.equal(operator.secure, false, 'Plain remote HTTP must work without Secure');
      await page.goto(origin + viewerPath);
      const iframe = page.locator('iframe');
      await iframe.waitFor();
      assert.equal(await iframe.getAttribute('sandbox'), 'allow-scripts');
      const frame = page.frames().find(frame => frame.parentFrame());
      await frame.waitForFunction(() => { const text = document.getElementById('results')?.textContent; if (!text) return false; const data = JSON.parse(text); return data.ws === 'browser-ws' && data.sse?.data === 'streamed'; }, {timeout: 15000});
      assert.equal(await frame.evaluate(() => self.origin), 'null');
      const result = JSON.parse(await frame.locator('#results').textContent());
      assert.equal(result.http.body, 'browser-http');
      for (const secret of ['cookie', 'authorization', 'edge']) assert.equal(result.http[secret], null, secret + ' must never reach app backend');
      assert.equal(result.sse.id, '7'); assert.equal(result.cookie, 'opaque-blocked'); assert.equal(result.storage, 'opaque-blocked'); assert.equal(result.parent, 'opaque-blocked');
      assert.equal(await frame.locator('#app').evaluate(node => getComputedStyle(node).color), 'rgb(12, 34, 56)');
      assert.equal(await frame.locator('#image').evaluate(image => image.naturalWidth), 2);
      assert.equal(await frame.evaluate(async () => await (await fetch('/cookies')).text()), 'app-only');
      assert.ok(!(await context.cookies(origin)).some(cookie => cookie.name === 'app_cookie'), 'App Set-Cookie must never create trusted cookies');
      assert.equal(await frame.evaluate(async target => { try { await fetch(target, {credentials: 'include'}); return 'unsafe'; } catch (_) { return 'blocked'; } }, origin + '/api/v1/agents'), 'blocked', 'Shim cannot ask parent for management destinations');
      assert.equal(await page.evaluate(async () => (await fetch('/api/v1/agents')).status), 200, 'Human parent remains authorized');
      // Genuine opaque native fetch, not the shim: no identity/capability bridge or CORS read is available.
      await page.goto(origin + '/health');
      const denied = await page.evaluate(target => new Promise(resolve => {
        const hostile = document.createElement('iframe'); hostile.sandbox = 'allow-scripts';
        const handler = event => { if (event.source === hostile.contentWindow && event.data?.type === 'denial') { removeEventListener('message', handler); hostile.remove(); resolve(event.data); } };
        addEventListener('message', handler);
        hostile.srcdoc = '<script>fetch(' + JSON.stringify(target) + ',{method:"POST",credentials:"include",headers:{"content-type":"application/json"},body:"{}"}).then(r=>parent.postMessage({type:"denial",status:r.status},"*")).catch(()=>parent.postMessage({type:"denial",blocked:true},"*"))<\/script>';
        document.body.append(hostile);
      }), origin + '/api/v1/agents');
      assert.ok(denied.blocked || [401, 403].includes(denied.status), 'Opaque frame must not gain management authority');
      assert.deepEqual(errors, [], 'Unexpected browser errors');
      evidence.transport.push({origin, ordinary_login_denied: true, operator_cookie_http_only: true, opaque_origin: true, static_html_css_script_image: true, fetch: true, sse_streaming: true, websocket: true, no_upstream_human_headers: true, no_trusted_app_cookie: true, management_denied: true});
      await context.close();
    }
    console.log(JSON.stringify(evidence, null, 2));
  } finally {
    await browser?.close();
    if (fixture?.pid) { try { process.kill(-fixture.pid, 'SIGTERM'); } catch (_) {} }
    if (temporary) fs.rmSync(temporary, {recursive: true, force: true});
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
