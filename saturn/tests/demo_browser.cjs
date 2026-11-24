/* Real Chromium proof of supported opaque-preview behavior. Requires `npm install playwright`
 * and `npx playwright install chromium`. Run from runtime root: node tests/demo_browser.cjs.
 * Local fixture tests HTTP transport, NOT namespace isolation; packaged-worker gates are separate.
 */
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {spawn, execFileSync} = require('node:child_process');
const https = require('node:https');
const http = require('node:http');
const {chromium} = require('playwright');

(async () => {
  let fixture;
  let browser;
  let temporary;
  let serve;
  let serveSource = '100.64.0.9';
  let serveSocket;
  let tailnetOrigin;
  try {
    const infoArg = process.argv.indexOf('--info');
    let infoFile;
    if (infoArg >= 0) infoFile = process.argv[infoArg + 1];
    else {
      temporary = fs.mkdtempSync(path.join(os.tmpdir(), 'saturn-demo-browser-'));
      infoFile = path.join(temporary, 'fixture.json');
      const keyFile = path.join(temporary, 'key.pem');
      const certFile = path.join(temporary, 'cert.pem');
      execFileSync('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-keyout', keyFile, '-out', certFile, '-days', '1', '-subj', '/CN=preview.saturn.test'], {stdio: 'ignore'});
      function upstream(req) {
        const headers = {...req.headers};
        for (const name of Object.keys(headers)) if (name.startsWith('tailscale-') || name.startsWith('x-forwarded-')) delete headers[name];
        headers.host = 'localhost';
        headers['tailscale-user-login'] = 'alice@example.test';
        headers['x-forwarded-for'] = serveSource;
        return http.request({socketPath: serveSocket, path: req.url, method: req.method, headers});
      }
      serve = https.createServer({key: fs.readFileSync(keyFile), cert: fs.readFileSync(certFile)}, (req, res) => {
        const proxy = upstream(req);
        proxy.on('response', response => { res.writeHead(response.statusCode, response.headers); response.pipe(res); });
        proxy.on('error', () => { res.writeHead(502); res.end(); });
        req.pipe(proxy);
      });
      serve.on('upgrade', (req, socket, head) => {
        const proxy = upstream(req);
        proxy.on('upgrade', (response, upstream, upstreamHead) => {
          socket.write('HTTP/1.1 101 Switching Protocols\r\n' + Object.entries(response.headers).map(([name, value]) => `${name}: ${value}`).join('\r\n') + '\r\n\r\n');
          if (head.length) upstream.write(head);
          if (upstreamHead.length) socket.write(upstreamHead);
          socket.pipe(upstream).pipe(socket);
          upstream.on('error', () => socket.destroy());
          socket.on('error', () => upstream.destroy());
        });
        proxy.on('response', response => { socket.end(`HTTP/1.1 ${response.statusCode} Rejected\r\nConnection: close\r\n\r\n`); });
        proxy.on('error', () => socket.destroy());
        proxy.end();
      });
      await new Promise(resolve => serve.listen(0, '127.0.0.1', resolve));
      tailnetOrigin = `https://preview.saturn.test:${serve.address().port}`;
      fixture = spawn('cargo', ['test', '--no-default-features', '--lib', 'api::demos::tests::browser_fixture', '--', '--ignored', '--nocapture'], {
        detached: true, env: {...process.env, CARGO_INCREMENTAL: '0', CARGO_PROFILE_DEV_DEBUG: '0', CARGO_PROFILE_TEST_DEBUG: '0', SATURN_DEMO_FIXTURE_INFO: infoFile, SATURN_DEMO_TAILNET_ORIGIN: tailnetOrigin}, stdio: ['ignore', 'inherit', 'inherit']
      });
      const deadline = Date.now() + 120000;
      while (!fs.existsSync(infoFile)) {
        if (fixture.exitCode !== null || Date.now() > deadline) throw Error('Browser fixture did not start');
        await new Promise(resolve => setTimeout(resolve, 100));
      }
    }
    const info = JSON.parse(fs.readFileSync(infoFile, 'utf8'));
    serveSocket = info.tailnet_socket;
    browser = await chromium.launch({headless: true, args: ['--no-sandbox', '--host-resolver-rules=MAP preview.saturn.test 127.0.0.1', '--no-proxy-server']});
    const evidence = {browser: browser.version(), transport: [], boundary: 'local test fixture; no namespace claim'};
    const origins = [`http://localhost:${info.port}`, `http://preview.saturn.test:${info.port}`];
    if (tailnetOrigin) origins.push(tailnetOrigin);
    for (const origin of origins) {
      const paired = origin !== tailnetOrigin;
      const context = await browser.newContext({ignoreHTTPSErrors: true});
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', error => errors.push(String(error)));
      await page.goto(origin + '/health');
      const login = await page.evaluate(async () => (await fetch('/api/v1/login', {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify({display_name: 'browser-' + location.hostname, existing: true})})).status);
      assert.equal(login, 200);
      const viewerPath = `/api/v1/demos/${info.id}/view`;
      assert.equal(await page.evaluate(async url => (await fetch(url)).status, viewerPath), paired ? 403 : 200, 'Ingress policy must match the browser path');
      if (paired) assert.equal(await page.evaluate(async token => (await fetch('/api/v1/operator/session', {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify({token})})).status, info.token), 204);
      const cookies = await context.cookies(origin + '/api/v1/agents');
      const operator = cookies.find(cookie => cookie.name === 'saturn_operator');
      if (paired) { assert.ok(operator?.httpOnly); assert.equal(operator.secure, false, 'Plain remote HTTP must work without Secure'); }
      else {
        assert.equal(operator, undefined, 'Tailnet browser must not pair');
        const recovered = await page.evaluate(async () => {
          const body = {display_name: 'browser-' + location.hostname};
          const post = body => fetch('/api/v1/login', {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify(body)});
          return [(await post(body)).status, (await post({...body, existing: true})).status];
        });
        assert.deepEqual(recovered, [409, 200]);
      }
      await page.goto(origin + viewerPath);
      const iframe = page.locator('iframe');
      await iframe.waitFor();
      assert.equal(await iframe.getAttribute('sandbox'), 'allow-scripts');
      const frame = page.frames().find(frame => frame.parentFrame());
      await frame.waitForFunction(() => { const text = document.getElementById('results')?.textContent; if (!text) return false; const data = JSON.parse(text); return data.ws === 'browser-ws' && data.sse?.data === 'streamed'; }, {timeout: 15000});
      assert.equal(await frame.evaluate(() => self.origin), 'null');
      const result = JSON.parse(await frame.locator('#results').textContent());
      assert.equal(result.http.body, 'browser-http');
      for (const secret of ['cookie', 'authorization', 'edge', 'tailnet']) assert.equal(result.http[secret], null, secret + ' must never reach app backend');
      assert.equal(result.sse.id, '7'); assert.equal(result.cookie, 'opaque-blocked'); assert.equal(result.storage, 'opaque-blocked'); assert.equal(result.parent, 'opaque-blocked');
      assert.equal(await frame.locator('#app').evaluate(node => getComputedStyle(node).color), 'rgb(12, 34, 56)');
      assert.equal(await frame.locator('#image').evaluate(image => image.naturalWidth), 2);
      assert.equal(await frame.evaluate(async () => await (await fetch('/cookies')).text()), 'app-only');
      assert.ok(!(await context.cookies(origin)).some(cookie => cookie.name === 'app_cookie'), 'App Set-Cookie must never create trusted cookies');
      assert.equal(await frame.evaluate(async target => { try { await fetch(target, {credentials: 'include'}); return 'unsafe'; } catch (_) { return 'blocked'; } }, origin + '/api/v1/agents'), 'blocked', 'Shim cannot ask parent for management destinations');
      assert.equal(await page.evaluate(async () => (await fetch('/api/v1/agents')).status), 200, 'Human parent remains authorized');
      // A native fragment click must scroll this document, not reload the viewer in the frame.
      const originalDocument = await frame.evaluateHandle(() => document);
      const navigationRequests = [];
      const recordNavigation = request => { if (request.isNavigationRequest()) navigationRequests.push(request.url()); };
      context.on('request', recordNavigation);
      await context.route('https://example.invalid/**', route => route.abort());
      await frame.locator('#fragment-link span').click();
      await frame.waitForFunction(() => location.hash === '#l2' && document.querySelector(':target')?.id === 'l2', undefined, {timeout: 5000});
      assert.equal(await frame.evaluate(() => document.scrollingElement.scrollTop > 0), true, 'Fragment must scroll within the preview');
      for (const id of ['other-path-link', 'external-link', 'parent-link', 'top-link', 'blank-link', 'ping-link', 'download-link']) {
        const link = frame.locator('#' + id);
        assert.equal(await link.getAttribute('href'), null, `${id} must be inert`);
        await link.click();
      }
      assert.equal(await frame.evaluate(original => document === original && location.href === 'about:srcdoc#l2', originalDocument), true, 'Only same-document navigation is allowed');
      await originalDocument.dispose();
      assert.equal(page.url(), origin + viewerPath, 'Viewer must not navigate');
      assert.equal(context.pages().length, 1, 'Links must not open another window');
      assert.deepEqual(navigationRequests, [], 'Links must not issue a document request');
      context.off('request', recordNavigation);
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
      if (!paired) {
        for (const source of ['100.101.102.103', 'fd7a:115c:a1e0::1']) {
          serveSource = source;
          assert.equal(await page.evaluate(async () => (await fetch('/api/v1/graph', {headers: {'tailscale-user-login': 'forged', 'x-forwarded-for': '100.64.0.9'}})).status), 403, 'Serve hairpin must not gain authority');
        }
        serveSource = '100.64.0.9';
        assert.equal(await page.evaluate(async () => (await fetch('/api/v1/graph')).status), 200);
      }
      evidence.transport.push({origin, ordinary_login_denied: paired, tailnet_without_pairing: !paired, operator_cookie_http_only: paired, opaque_origin: true, static_html_css_script_image: true, fetch: true, sse_streaming: true, websocket: true, no_upstream_human_headers: true, no_trusted_app_cookie: true, management_denied: true});
      await context.close();
    }
    console.log(JSON.stringify(evidence, null, 2));
  } finally {
    await browser?.close();
    serve?.closeAllConnections();
    serve?.close();
    if (fixture?.pid) { try { process.kill(-fixture.pid, 'SIGTERM'); } catch (_) {} }
    if (temporary) fs.rmSync(temporary, {recursive: true, force: true});
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
